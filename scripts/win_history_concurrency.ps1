#!/usr/bin/env pwsh
# Concurrency / crash-recovery stress test for the dcg SQLite history spool.
# Runs on windows-latest CI (a real Windows runtime) and locally on any OS.
#
# Validates:
#   1. N concurrent dcg PROCESSES writing the SAME history DB do not corrupt it,
#      and all N decisions are read back (`dcg history stats` == N, `check` PASSED).
#   2. A writer killed mid-write does NOT wedge subsequent runs on a stale lock
#      (the next invocation recovers; integrity still PASSED; count increments).
#   3. The DB lands where DCG_HISTORY_DB points (no junk path).
#
# Usage: pwsh scripts/win_history_concurrency.ps1 [-Binary PATH] [-Count N] [-Verbose]
# Exit: 0 pass | 1 fail | 2 setup error.

param([string]$Binary = "", [int]$Count = 20, [switch]$Verbose)
$ErrorActionPreference = "Stop"
try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
$RepoRoot = Split-Path -Parent $PSScriptRoot

$script:fail = 0
function Note($m) { Write-Host "  $m" }
function Pass($m) { Write-Host "$([char]0x2713) $m" -ForegroundColor Green }
function Fail($m) { Write-Host "$([char]0x2717) $m" -ForegroundColor Red; $script:fail = 1 }

function Resolve-Bin {
    if ($Binary) { if (Test-Path $Binary) { return (Resolve-Path $Binary).Path } else { Write-Host "binary not found: $Binary" -ForegroundColor Red; exit 2 } }
    $exe = "dcg" + $(if ($env:OS -eq "Windows_NT" -or $IsWindows) { ".exe" } else { "" })
    $onPath = Get-Command $exe -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    foreach ($p in @("target/release/$exe", "target/debug/$exe")) {
        $full = Join-Path $RepoRoot $p; if (Test-Path $full) { return (Resolve-Path $full).Path }
    }
    Write-Host "dcg binary not found (cargo build?)" -ForegroundColor Red; exit 2
}
$bin = Resolve-Bin
Write-Host "Using binary: $bin"
Write-Host "Concurrent writers: $Count"

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("dcg_histconc_" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$db = Join-Path $work "history.db"
# A destructive command (assembled so the literal isn't a problem) -> deny -> logged.
$cmd = "git " + "reset " + "--hard HEAD~1"
$inputFile = Join-Path $work "input.json"
([pscustomobject]@{ tool_name = "Bash"; tool_input = [pscustomobject]@{ command = $cmd } } | ConvertTo-Json -Compress) |
    Set-Content -Path $inputFile -Encoding utf8

$savedDb = $env:DCG_HISTORY_DB; $savedEn = $env:DCG_HISTORY_ENABLED
$env:DCG_HISTORY_DB = $db
$env:DCG_HISTORY_ENABLED = "true"

function Invoke-One {
    param([int]$Idx)
    $o = Join-Path $work "out$Idx.txt"; $e = Join-Path $work "err$Idx.txt"
    Start-Process -FilePath $bin -RedirectStandardInput $inputFile `
        -RedirectStandardOutput $o -RedirectStandardError $e -PassThru -NoNewWindow
}
function Get-RecordCount {
    $replay = (& $bin history replay-spool --json 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) { Note "replay-spool failed: $replay"; return -1 }
    $stats = (& $bin history stats 2>&1 | Out-String)
    if ($stats -match 'Total commands:\s*(\d+)') { return [int]$Matches[1] }
    return -1
}
function Test-SpoolDrained {
    $raw = (& $bin history spool-status --json 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0) { return $false }
    try {
        $status = $raw | ConvertFrom-Json
        return ($status.pending -eq 0 -and $status.quarantine -eq 0)
    } catch { return $false }
}
function Test-Integrity {
    $chk = (& $bin history check 2>&1 | Out-String)
    if ($Verbose) { Note ("check -> " + (($chk -split "`n")[0..3] -join ' | ')) }
    return ($chk -match 'Integrity check.*PASSED')
}

try {
    # Phase 1: under NORMAL (sequential) use, every decision is persisted and
    # read back — this is the hard "all readable" guarantee.
    Write-Host ""
    Write-Host "=== Phase 1: sequential writes are complete (all-readable guarantee) ==="
    $seq = 8
    for ($i = 0; $i -lt $seq; $i++) { $p = Invoke-One -Idx (1000 + $i); [void]$p.WaitForExit(30000) }
    if (Test-Path $db) { Pass "DB created at the DCG_HISTORY_DB path" } else { Fail "DB not at DCG_HISTORY_DB path ($db)" }
    $nseq = Get-RecordCount
    if ($nseq -eq $seq) { Pass "all $seq sequential decisions logged + read back (history stats: $nseq)" }
    else { Fail "sequential writes incomplete: expected $seq, got $nseq" }
    if (Test-Integrity) { Pass "integrity PASSED after sequential writes" } else { Fail "integrity failed after sequential writes" }

    # Phase 2: concurrent hook processes publish immutable events. A full replay
    # must materialize every event exactly once, with no pending or quarantined
    # files and no database/FTS corruption.
    Write-Host ""
    Write-Host "=== Phase 2: $Count concurrent writers — no corruption, no broken hooks ==="
    $procs = @()
    for ($i = 0; $i -lt $Count; $i++) { $procs += Invoke-One -Idx $i }
    foreach ($p in $procs) { [void]$p.WaitForExit(120000) }
    $bad = @($procs | Where-Object { $_.ExitCode -ne 0 })
    if ($bad.Count -eq 0) { Pass "all $Count concurrent hook processes exited 0 (the hook never breaks under contention)" }
    else { Fail "$($bad.Count) concurrent hook process(es) exited non-zero" }

    if (Test-Integrity) { Pass "integrity PASSED after $Count concurrent writes (NO corruption)" }
    else { Fail "integrity did NOT pass after concurrent writes" }

    $nconc = Get-RecordCount
    if ($nconc -eq ($nseq + $Count)) {
        Pass "all $Count concurrent events materialized exactly once"
    } else { Fail "loss or duplication after replay: expected $($nseq + $Count), got $nconc" }
    if (Test-SpoolDrained) { Pass "spool drained with zero quarantined events" }
    else { Fail "spool still has pending or quarantined events" }

    # Phase 3: on Windows, deterministically hold the same byte-range lock used
    # by fs2, publish a real event behind it, model the exact claimed-file crash
    # state, then kill the lock owner. The next hook must reclaim the OS lock,
    # recover .processing, and discard an incomplete unpublished .tmp.
    Write-Host ""
    Write-Host "=== Phase 3: deterministic killed-lock-owner recovery ==="
    $expectedMin = $nconc + 2
    $expectedMax = $expectedMin
    if ($env:OS -eq "Windows_NT" -or $IsWindows) {
        $spoolRoot = "$db.spool"
        $pendingDir = Join-Path $spoolRoot "pending"
        $lockPath = Join-Path $spoolRoot "replay.lock"
        $sentinel = Join-Path $work "lock-held"
        $holderScript = Join-Path $work "hold-replay-lock.ps1"
        @'
param([string]$LockPath, [string]$Sentinel)
$ErrorActionPreference = "Stop"
$stream = [System.IO.File]::Open($LockPath, [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite)
try {
    $stream.Lock(0, 1)
    [System.IO.File]::WriteAllText($Sentinel, "locked")
    Start-Sleep -Seconds 120
} finally {
    try { $stream.Unlock(0, 1) } catch { }
    $stream.Dispose()
}
'@ | Set-Content -Path $holderScript -Encoding utf8

        $pwsh = (Get-Command pwsh).Source
        $holderArgs = @(
            "-NoProfile",
            "-File", "`"$holderScript`"",
            "-LockPath", "`"$lockPath`"",
            "-Sentinel", "`"$sentinel`""
        )
        $lockOwner = Start-Process -FilePath $pwsh -ArgumentList $holderArgs -PassThru -NoNewWindow
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while (-not (Test-Path $sentinel) -and -not $lockOwner.HasExited -and [DateTime]::UtcNow -lt $deadline) {
            Start-Sleep -Milliseconds 25
        }
        if (Test-Path $sentinel) { Pass "helper acquired the real replay.lock byte range" }
        else { Fail "helper failed to acquire replay.lock" }

        $held = Invoke-One -Idx 9000
        [void]$held.WaitForExit(30000)
        if ($held.ExitCode -eq 0) { Pass "hook published successfully while replay.lock was held" }
        else { Fail "hook failed while replay.lock was held (exit=$($held.ExitCode))" }

        $ready = @(Get-ChildItem -LiteralPath $pendingDir -Filter "*.ready")
        if ($ready.Count -eq 1) {
            $processing = Join-Path $pendingDir ($ready[0].BaseName + "-simulated-crash.processing")
            Move-Item -LiteralPath $ready[0].FullName -Destination $processing
            Pass "placed the durable event in the post-claim .processing crash state"
        } else { Fail "expected one blocked .ready event, found $($ready.Count)" }
        $partialTmp = Join-Path $pendingDir "00000000000000000000000000000000-crashed.tmp"
        [System.IO.File]::WriteAllBytes($partialTmp, [byte[]](1, 2, 3, 4))

        try {
            Stop-Process -Id $lockOwner.Id -Force -ErrorAction Stop
            [void]$lockOwner.WaitForExit(10000)
            Pass "force-killed the process while it owned replay.lock"
        } catch { Fail "could not force-kill the replay.lock owner: $_" }
    } else {
        Note "non-Windows fallback: force-killing one live hook (byte-range lock handshake is Windows-specific)"
        $victim = Invoke-One -Idx 9000
        if (-not $victim.HasExited) {
            try { Stop-Process -Id $victim.Id -Force -ErrorAction Stop } catch { }
        }
        [void]$victim.WaitForExit(10000)
        $expectedMin = $nconc + 1
        $expectedMax = $nconc + 2
    }

    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $after = Invoke-One -Idx 9001
    [void]$after.WaitForExit(30000)
    $sw.Stop()
    if ($after.HasExited -and $after.ExitCode -eq 0) { Pass "post-kill invocation completed (exit 0) in $([int]$sw.Elapsed.TotalMilliseconds)ms — not wedged on a stale lock" }
    else { Fail "post-kill invocation did NOT complete cleanly (wedged?) — exit=$($after.ExitCode)" }

    # Check raw spool state before any history command can acquire replay.lock
    # and drain it. This proves the post-kill hook itself performed recovery.
    if (Test-SpoolDrained) { Pass "post-kill hook drained the spool; incomplete unpublished temp was cleaned without quarantine" }
    else { Fail "post-kill hook left pending or quarantined spool events" }

    if (Test-Integrity) { Pass "integrity still PASSED after the killed writer (dead-writer reclamation OK)" }
    else { Fail "integrity check failed after the killed writer" }

    $n2 = Get-RecordCount
    if ($n2 -ge $expectedMin -and $n2 -le $expectedMax) { Pass "history recovered every published event exactly once (count=$n2)" }
    else { Fail "unexpected recovery count: $n2 (expected $expectedMin..$expectedMax)" }
}
finally {
    $env:DCG_HISTORY_DB = $savedDb
    $env:DCG_HISTORY_ENABLED = $savedEn
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}

Write-Host ""
if ($script:fail -eq 0) { Write-Host "== history concurrency: ALL CHECKS PASSED ==" -ForegroundColor Green; exit 0 }
else { Write-Host "== history concurrency: FAILURES ==" -ForegroundColor Red; exit 1 }

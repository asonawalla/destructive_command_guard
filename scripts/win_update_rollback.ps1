#!/usr/bin/env pwsh
# Fork rollback-guard e2e. Runs on windows-latest CI.
#
# This distribution disables updater-managed rollback because legacy backup
# metadata authenticates neither distribution identity nor content checksum.
# The Windows swap primitive remains covered by its native Rust unit test. This
# process-level harness proves a fabricated backup cannot bypass the fork guard,
# the running binary remains byte-identical, and backup discovery stays read-only.
#
# Hermetic (NO network): we fabricate a backup under data_dir()\dcg\backups and run
# `dcg update --rollback`. The custom-distribution guard must reject before
# backup selection or replacement on every platform.
#
# Usage: pwsh scripts/win_update_rollback.ps1 [-Binary PATH] [-Verbose]
# Exit: 0 pass | 1 fail | 2 setup error.

param([string]$Binary = "", [switch]$Verbose)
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
$srcBin = Resolve-Bin
$onWindows = ($env:OS -eq "Windows_NT") -or $IsWindows
$exeName = "dcg" + $(if ($onWindows) { ".exe" } else { "" })
Write-Host "Using binary: $srcBin (windows=$onWindows)"

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("dcg_rb_" + [Guid]::NewGuid().ToString('N'))
$data = Join-Path $work "data"
$bdir = Join-Path (Join-Path $data "dcg") "backups"
New-Item -ItemType Directory -Path $bdir -Force | Out-Null
$dest = Join-Path $work "bin"; New-Item -ItemType Directory -Path $dest | Out-Null
$destBin = Join-Path $dest $exeName
Copy-Item $srcBin $destBin -Force

# Fabricate a backup of an "older" version (a copy of the same binary so --version
# still works after the swap). data_dir(): %APPDATA% on Windows, $XDG_DATA_HOME (or
# ~/.local/share) on Linux — set both so the sandbox applies on either platform.
$ts = [int][DateTimeOffset]::UtcNow.ToUnixTimeSeconds() - 100  # culture-independent
$artname = "dcg-0.0.1-$ts"
Copy-Item $srcBin (Join-Path $bdir $artname) -Force
[pscustomobject]@{ version = "0.0.1"; created_at = $ts; original_path = $destBin } |
    ConvertTo-Json -Compress | Set-Content -Path (Join-Path $bdir "$artname.json") -Encoding utf8

$savedAppData = $env:APPDATA; $savedXdg = $env:XDG_DATA_HOME; $savedHome = $env:HOME; $savedUserProfile = $env:USERPROFILE
$env:APPDATA = $data
$env:XDG_DATA_HOME = $data
$env:HOME = $work
$env:USERPROFILE = $work

function Run-Dcg([string[]]$CmdArgs, [string]$Stdin = "") {
    $o = Join-Path $work "o.txt"; $e = Join-Path $work "e.txt"
    $inFile = $null
    if ($Stdin) { $inFile = Join-Path $work "i.txt"; Set-Content -Path $inFile -Value $Stdin -Encoding utf8 }
    $sp = @{ FilePath = $destBin; ArgumentList = $CmdArgs; RedirectStandardOutput = $o; RedirectStandardError = $e; PassThru = $true; NoNewWindow = $true }
    if ($inFile) { $sp.RedirectStandardInput = $inFile }
    $p = Start-Process @sp
    [void]$p.WaitForExit(60000)
    $out = ((Get-Content -Raw $o -ErrorAction SilentlyContinue) + "`n" + (Get-Content -Raw $e -ErrorAction SilentlyContinue))
    [pscustomobject]@{ Code = $p.ExitCode; Out = $out }
}

try {
    Write-Host ""
    Write-Host "=== Phase 1: backup discovery (cross-platform) ==="
    $lv = Run-Dcg @("update", "--list-versions")
    if ($lv.Code -eq 0 -and $lv.Out -match 'v?0\.0\.1') { Pass "fabricated backup discovered by 'update --list-versions' (v0.0.1)" }
    else { Fail "backup not discovered: exit $($lv.Code), out=$($lv.Out.Trim())" }

    Write-Host ""
    Write-Host "=== Phase 2: custom distribution refuses unauthenticated rollback ==="
    $beforeHash = (Get-FileHash $destBin -Algorithm SHA256).Hash
    $rb = Run-Dcg @("update", "--rollback")
    if ($rb.Code -ne 0 -and
        $rb.Out -match 'custom distribution' -and
        $rb.Out -match 'checksum' -and
        $rb.Out -match 'docs/fork-maintenance.md') {
        Pass "'update --rollback' refused the unauthenticated backup before replacement"
    } else {
        Fail "custom rollback guard failed: exit $($rb.Code), out=$($rb.Out.Trim())"
    }
    if (Test-Path $destBin) {
        $afterHash = (Get-FileHash $destBin -Algorithm SHA256).Hash
        if ($afterHash -eq $beforeHash) { Pass "running binary remained byte-identical" }
        else { Fail "running binary changed despite rollback refusal" }
        $v = Run-Dcg @("--version")
        if ($v.Code -eq 0) { Pass "guarded binary still runs (--version OK)" }
        else { Fail "guarded binary no longer runs" }
    } else { Fail "binary missing after rollback refusal" }
    $stale = Get-ChildItem -Path $dest -Filter '*.old' -ErrorAction SilentlyContinue
    if (-not $stale) { Pass "rollback refusal created no stale <name>.exe.old" }
    else { Fail "rollback refusal left stale swap file: $($stale.Name)" }

    Write-Host ""
    Write-Host "=== Phase 3: guard runs before empty-backup lookup ==="
    Remove-Item -Recurse -Force $bdir -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $bdir -Force | Out-Null
    $nb = Run-Dcg @("update", "--rollback")
    if ($nb.Code -ne 0 -and
        $nb.Out -match 'custom distribution' -and
        $nb.Out -notmatch 'No backup versions available') {
        Pass "distribution guard ran before backup lookup"
    } else {
        Fail "rollback-no-backup guard unexpected: exit $($nb.Code), out=$($nb.Out.Trim())"
    }
}
finally {
    $env:APPDATA = $savedAppData; $env:XDG_DATA_HOME = $savedXdg; $env:HOME = $savedHome; $env:USERPROFILE = $savedUserProfile
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}

Write-Host ""
if ($script:fail -eq 0) { Write-Host "== fork rollback guard e2e: ALL CHECKS PASSED ==" -ForegroundColor Green; exit 0 }
else { Write-Host "== fork rollback guard e2e: FAILURES ==" -ForegroundColor Red; exit 1 }

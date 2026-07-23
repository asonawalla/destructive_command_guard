# dcg on Windows (native)

dcg runs as a **native Windows** binary (`x86_64-pc-windows-msvc` or
`aarch64-pc-windows-msvc`), not just under WSL. This page documents
Windows-specific behavior, paths, default protection, and honest limitations.
(Under WSL, dcg behaves exactly as on Linux — this page is about the native
`dcg.exe`.)

## Install / update / uninstall

This fork has no native Windows release artifact. Build a reviewed immutable
commit with the pinned Rust toolchain. The hardened operator snippets below
require supported PowerShell 7.4+ (`pwsh`); the `dcg.exe` binary itself does not. They disable
PowerShell's optional native-stderr promotion and check `$LASTEXITCODE`
explicitly, so dcg's intentional distribution banner on stderr is not treated
as a command failure:

```powershell
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'PowerShell 7.4+ is required' }
$PSNativeCommandUseErrorActionPreference = $false
$ApprovedSha = 'APPROVED_FULL_COMMIT_SHA'
git clone https://github.com/blueprint-audiences/destructive_command_guard.git
if ($LASTEXITCODE -ne 0) { throw 'git clone failed' }
Set-Location destructive_command_guard
git fetch origin fix/vanilla-sqlite-history-spool
if ($LASTEXITCODE -ne 0) { throw 'git fetch failed' }
git checkout --detach $ApprovedSha
if ($LASTEXITCODE -ne 0) { throw 'git checkout failed' }
$ResolvedSha = git rev-parse HEAD
if (($LASTEXITCODE -ne 0) -or ($ResolvedSha -ne $ApprovedSha)) {
  throw 'source SHA mismatch'
}
$SourceStatus = git status --porcelain
if ($LASTEXITCODE -ne 0) { throw 'git status failed' }
if ($SourceStatus) { throw 'source checkout is not clean' }
cargo build --locked --release
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
.\target\release\dcg.exe --version
if ($LASTEXITCODE -ne 0) { throw 'candidate version check failed' }
Get-FileHash .\target\release\dcg.exe -Algorithm SHA256
```

Replace the placeholder with an approved 40-character commit. Before replacing
the live executable, close Codex and every other agent that can invoke dcg and
verify no `dcg.exe` process remains. Stage the candidate in the destination
directory, copy the old binary to a unique backup, verify that copy, then use
`Move-Item -Force` for the final replacement. Windows cannot replace a running
executable reliably. Follow the cross-platform identity, history-smoke,
quiescent-snapshot, and Codex `hooks.json` checks in
[`fork-maintenance.md`](fork-maintenance.md#build-and-install-the-fork).

The default per-user staging sequence is:

```powershell
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'PowerShell 7.4+ is required' }
$PSNativeCommandUseErrorActionPreference = $false
$Stamp = (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')
$LiveDir = Join-Path $env:USERPROFILE '.local\bin'
$Live = Join-Path $LiveDir 'dcg.exe'
$Candidate = Join-Path $LiveDir "dcg.blueprint-candidate-$ApprovedSha.exe"
$BackupDir = Join-Path $env:LOCALAPPDATA 'dcg-fork\backups'
$Backup = Join-Path $BackupDir "dcg-before-blueprint-$Stamp.exe"
if ((Test-Path $Candidate) -or (Test-Path $Backup)) { throw 'staging path exists' }
New-Item -ItemType Directory -Force -Path $LiveDir, $BackupDir | Out-Null
Copy-Item .\target\release\dcg.exe $Candidate
& $Candidate --version
if ($LASTEXITCODE -ne 0) { throw 'candidate version check failed' }
$CandidateHash = (Get-FileHash $Candidate -Algorithm SHA256).Hash
Write-Host "candidate sha256=$CandidateHash"
if (Test-Path $Live) {
  Copy-Item $Live $Backup
  if ((Get-FileHash $Live).Hash -ne (Get-FileHash $Backup).Hash) {
    throw 'binary backup verification failed'
  }
}
```

Before promoting the candidate, run a native functional smoke with every
mutable path isolated from operator state. The function restores the caller's
environment and working directory even on failure:

```powershell
if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'PowerShell 7.4+ is required' }
$PSNativeCommandUseErrorActionPreference = $false
function Invoke-ForkSmoke([string]$Binary) {
  $ErrorActionPreference = 'Stop'
  $SmokeRoot = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid())
  New-Item -ItemType Directory -Path $SmokeRoot | Out-Null
  $SmokeConfig = Join-Path $SmokeRoot 'config.toml'
  [System.IO.File]::WriteAllText(
    $SmokeConfig,
    "[general]`nself_heal_hook = false`ncheck_updates = false`n" +
      "[history]`nenabled = true`nredaction_mode = `"pattern`"`n",
    [System.Text.UTF8Encoding]::new($false)
  )
  $Names = @('DCG_CONFIG', 'DCG_HISTORY_DB', 'DCG_HISTORY_DISABLED',
    'DCG_PENDING_EXCEPTIONS_PATH', 'DCG_ALLOW_ONCE_PATH',
    'DCG_HISTORY_ENABLED', 'DCG_HISTORY_REDACTION_MODE', 'DCG_PACKS',
    'DCG_DISABLE', 'DCG_CUSTOM_PATHS', 'DCG_POLICY_DEFAULT_MODE',
    'DCG_POLICY_OBSERVE_UNTIL', 'DCG_SELF_HEAL_HOOK',
    'DCG_ALLOW_ONCE_SECRET', 'DCG_SESSION_ID', 'DCG_NO_SELF_HEAL',
    'DCG_NO_UPDATE_CHECK', 'DCG_BYPASS', 'XDG_CONFIG_HOME',
    'DCG_ALLOWLIST_SYSTEM_PATH')
  $Saved = @{}
  foreach ($Name in $Names) {
    $Saved[$Name] = [Environment]::GetEnvironmentVariable($Name, 'Process')
  }
  $OldLocation = Get-Location
  try {
    foreach ($Name in $Names) {
      [Environment]::SetEnvironmentVariable($Name, $null, 'Process')
    }
    [Environment]::SetEnvironmentVariable('DCG_CONFIG', $SmokeConfig, 'Process')
    [Environment]::SetEnvironmentVariable('DCG_HISTORY_DB',
      (Join-Path $SmokeRoot 'history.db'), 'Process')
    [Environment]::SetEnvironmentVariable('DCG_HISTORY_DISABLED', $null, 'Process')
    [Environment]::SetEnvironmentVariable('DCG_PENDING_EXCEPTIONS_PATH',
      (Join-Path $SmokeRoot 'pending.jsonl'), 'Process')
    [Environment]::SetEnvironmentVariable('DCG_ALLOW_ONCE_PATH',
      (Join-Path $SmokeRoot 'allow-once.jsonl'), 'Process')
    [Environment]::SetEnvironmentVariable('DCG_NO_SELF_HEAL', '1', 'Process')
    [Environment]::SetEnvironmentVariable('DCG_NO_UPDATE_CHECK', '1', 'Process')
    [Environment]::SetEnvironmentVariable('XDG_CONFIG_HOME',
      (Join-Path $SmokeRoot 'xdg-config'), 'Process')
    [Environment]::SetEnvironmentVariable('DCG_ALLOWLIST_SYSTEM_PATH',
      (Join-Path $SmokeRoot 'system-allowlist.toml'), 'Process')
    Set-Location $SmokeRoot

    $VersionText = (& $Binary --version 2>&1 | Out-String)
    if ($LASTEXITCODE -ne 0 -or
        $VersionText -notmatch 'Distribution: blueprint-audiences/destructive_command_guard') {
      throw 'candidate does not identify the Blueprint fork distribution'
    }
    $UpdateText = (& $Binary update --version not-a-semver --force 2>&1 | Out-String)
    if ($LASTEXITCODE -eq 0 -or
        $UpdateText -notmatch 'blueprint-audiences/destructive_command_guard' -or
        $UpdateText -notmatch 'pinned upstream installer' -or
        $UpdateText -match '(?i)download|installing') {
      throw 'candidate updater guard did not fail closed before download work'
    }

    $AllowPayload = @{ session_id='fork-smoke'; turn_id='allow-1';
      hook_event_name='PreToolUse'; tool_name='Bash';
      tool_input=@{command='git status'}; tool_use_id='allow-1' } |
      ConvertTo-Json -Compress
    $AllowOut = $AllowPayload | & $Binary
    if ($LASTEXITCODE -ne 0 -or $AllowOut) { throw 'allow hook smoke failed' }

    $DenyPayload = @{ session_id='fork-smoke'; turn_id='deny-1';
      hook_event_name='PreToolUse'; tool_name='Bash';
      tool_input=@{command='git reset --hard HEAD~1'}; tool_use_id='deny-1' } |
      ConvertTo-Json -Compress
    $Deny = ($DenyPayload | & $Binary) | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or
        $Deny.hookSpecificOutput.permissionDecision -ne 'deny') {
      throw 'deny hook smoke failed'
    }

    $Replay = (& $Binary history replay-spool --json) | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $Replay.lock_busy -or $Replay.pending -ne 0 -or
        $Replay.deferred -ne 0 -or $Replay.quarantined -ne 0) {
      throw 'spool replay smoke failed'
    }
    $Stats = (& $Binary history stats --json) | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $Stats.total_commands -ne 2 -or
        $Stats.outcomes.allowed -ne 1 -or $Stats.outcomes.denied -ne 1) {
      throw 'history materialization smoke failed'
    }
    & $Binary history check --strict --json | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'strict history check failed' }
  } finally {
    Set-Location $OldLocation
    foreach ($Name in $Names) {
      [Environment]::SetEnvironmentVariable($Name, $Saved[$Name], 'Process')
    }
  }
  Write-Host "isolated smoke artifacts retained at $SmokeRoot"
}

Invoke-ForkSmoke $Candidate
Move-Item -Force $Candidate $Live
if ((Get-FileHash $Live -Algorithm SHA256).Hash -ne $CandidateHash) {
  throw 'promoted binary checksum mismatch'
}
& $Live --version
if ($LASTEXITCODE -ne 0) { throw 'promoted binary version check failed' }
```

Merge the verified absolute path without overwriting coexisting hooks. This
replaces only command hooks whose executable basename is exactly `dcg` or
`dcg.exe`, writes UTF-8 without a BOM, reloads the file, and requires exactly
one exact Bash command entry:

```powershell
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'PowerShell 7.4+ is required' }
$PSNativeCommandUseErrorActionPreference = $false
$HooksPath = Join-Path $env:USERPROFILE '.codex\hooks.json'
$LiveCommand = '"' + $Live + '"'
$HooksExisted = Test-Path $HooksPath
if ($HooksExisted) {
  $OriginalHooksHash = (Get-FileHash $HooksPath -Algorithm SHA256).Hash
  $Config = Get-Content -Raw -Encoding UTF8 -LiteralPath $HooksPath | ConvertFrom-Json
} else {
  New-Item -ItemType Directory -Force -Path (Split-Path $HooksPath) | Out-Null
  $Config = [pscustomobject]@{}
}
if ($Config -isnot [pscustomobject]) { throw 'hooks.json root must be an object' }
$HooksProperty = $Config.PSObject.Properties['hooks']
if ($null -eq $HooksProperty) {
  $Config | Add-Member -NotePropertyName hooks -NotePropertyValue ([pscustomobject]@{})
} elseif ($Config.hooks -isnot [pscustomobject]) {
  throw 'hooks.json hooks must be an object'
}
$PreToolUseProperty = $Config.hooks.PSObject.Properties['PreToolUse']
if ($null -eq $PreToolUseProperty) {
  $Config.hooks | Add-Member -NotePropertyName PreToolUse -NotePropertyValue @()
} elseif ($Config.hooks.PreToolUse -isnot [System.Array]) {
  throw 'hooks.json hooks.PreToolUse must be an array'
}

function Get-DcgCommandName([string]$Command) {
  if ([string]::IsNullOrWhiteSpace($Command)) { return '' }
  $Trimmed = $Command.Trim()
  if ($Trimmed.StartsWith('"')) {
    $End = $Trimmed.IndexOf('"', 1)
    if ($End -gt 0) { $Program = $Trimmed.Substring(1, $End - 1) }
    else { $Program = $Trimmed.Trim('"') }
  } elseif ($Trimmed.StartsWith("'")) {
    $End = $Trimmed.IndexOf("'", 1)
    if ($End -gt 0) { $Program = $Trimmed.Substring(1, $End - 1) }
    else { $Program = $Trimmed.Trim("'") }
  } else {
    $Program = ($Trimmed -split '\s+', 2)[0]
  }
  $Name = ((($Program -replace '\\', '/') -split '/')[-1]).ToLowerInvariant()
  if ($Name -ne 'dcg' -and $Name -ne 'dcg.exe' -and
      $Trimmed -match '(?i)(?:^|[^A-Za-z0-9_.-])dcg(?:\.exe)?(?:$|[^A-Za-z0-9_.-])') {
    throw 'ambiguous command containing dcg; quote a direct path or review manually'
  }
  return $Name
}

function Test-DcgHookCommand([string]$Command) {
  if ($Command.Trim() -eq $Live) { return $true }
  $Name = Get-DcgCommandName $Command
  return ($Name -eq 'dcg') -or ($Name -eq 'dcg.exe')
}

$Retained = [System.Collections.Generic.List[object]]::new()
foreach ($Entry in @($Config.hooks.PreToolUse)) {
  if ($Entry -isnot [pscustomobject] -or $Entry.matcher -isnot [string] -or
      $Entry.hooks -isnot [System.Array]) {
    throw 'malformed PreToolUse hook entry'
  }
  foreach ($Hook in @($Entry.hooks)) {
    if ($Hook -isnot [pscustomobject]) { throw 'malformed command hook entry' }
    if ($Hook.type -eq 'command' -and $Hook.command -isnot [string]) {
      throw 'command hook is missing a string command'
    }
  }
  if ($Entry.matcher -eq 'Bash') {
    $OtherHooks = @($Entry.hooks | Where-Object {
      -not (($_.type -eq 'command') -and (Test-DcgHookCommand $_.command))
    })
    if ($OtherHooks.Count -gt 0) {
      $Entry.hooks = $OtherHooks
      $Retained.Add($Entry)
    }
  } else {
    $Retained.Add($Entry)
  }
}
$ForkEntry = [ordered]@{
  matcher = 'Bash'
  hooks = @([ordered]@{ type = 'command'; command = $LiveCommand })
}
$Config.hooks.PreToolUse = @($ForkEntry) + @($Retained)
$Json = $Config | ConvertTo-Json -Depth 100
$HooksTemp = Join-Path (Split-Path $HooksPath) `
  ('.hooks.json.blueprint-' + [guid]::NewGuid() + '.tmp')
if (Test-Path $HooksTemp) { throw 'temporary hook path already exists' }
[System.IO.File]::WriteAllText(
  $HooksTemp,
  $Json + [Environment]::NewLine,
  [System.Text.UTF8Encoding]::new($false)
)
$Bytes = [System.IO.File]::ReadAllBytes($HooksTemp)
if (($Bytes.Length -ge 3) -and $Bytes[0] -eq 0xEF -and
    $Bytes[1] -eq 0xBB -and $Bytes[2] -eq 0xBF) {
  throw 'hooks.json unexpectedly has a UTF-8 BOM'
}
$Reloaded = Get-Content -Raw -Encoding UTF8 -LiteralPath $HooksTemp | ConvertFrom-Json
$AllDcgCommands = @(
  foreach ($Entry in @($Reloaded.hooks.PreToolUse)) {
    foreach ($Hook in @($Entry.hooks)) {
      if ($Hook.type -eq 'command' -and (Test-DcgHookCommand $Hook.command)) {
        [pscustomobject]@{ matcher = $Entry.matcher; command = $Hook.command }
      }
    }
  }
)
$ExactMatches = @(
  $AllDcgCommands |
    Where-Object { $_.matcher -eq 'Bash' -and $_.command -eq $LiveCommand }
)
if ($AllDcgCommands.Count -ne 1 -or $ExactMatches.Count -ne 1) {
  throw 'expected exactly one dcg hook and one exact verified fork command'
}
if ($HooksExisted) {
  $HookStamp = (Get-Date).ToUniversalTime().ToString('yyyyMMddTHHmmssZ')
  $HooksBackup = "$HooksPath.before-blueprint-$HookStamp"
  if (Test-Path $HooksBackup) { throw 'hook backup path already exists' }
  Copy-Item $HooksPath $HooksBackup
  if ((Get-FileHash $HooksPath).Hash -ne (Get-FileHash $HooksBackup).Hash) {
    throw 'hook configuration backup verification failed'
  }
  if ((Get-FileHash $HooksPath -Algorithm SHA256).Hash -ne $OriginalHooksHash) {
    throw 'hooks.json changed concurrently; refusing to overwrite it'
  }
  [System.IO.File]::Replace($HooksTemp, $HooksPath, $null)
} else {
  Move-Item $HooksTemp $HooksPath
}
$Final = Get-Content -Raw -Encoding UTF8 -LiteralPath $HooksPath | ConvertFrom-Json
$FinalMatches = @(
  $Final.hooks.PreToolUse |
    Where-Object { $_.matcher -eq 'Bash' } |
    ForEach-Object { $_.hooks } |
    Where-Object { $_.type -eq 'command' -and $_.command -eq $LiveCommand }
)
if ($FinalMatches.Count -ne 1) { throw 'final hook validation failed' }
```

Open Codex `/hooks` once to trust the merged hook.

Upstream release checks remain available:

```powershell
& $Live update --check
```

A bare upstream-installing `dcg update` refuses on this distribution.
`dcg update --allow-upstream` fails closed on Windows because a waiting dcg.exe
cannot safely be overwritten by `install.ps1`. To decommission, quiesce writers,
snapshot all history state, close every dcg.exe, then run a pinned upstream
installer directly. Before any upstream hook restarts, disable its effective
history or point it at a distinct fresh disposable absolute database; never
point it at the preserved v7 database or spool. Either choice interrupts
required history, so if continuous history is required, do not decommission
until upstream supports v7 and this spool. The exact verified installer
procedure is in
[`fork-maintenance.md`](fork-maintenance.md#pinned-windows-upstream-retirement).
`dcg update --rollback` is disabled on the fork because its
backup metadata has no distribution identity or checksum.

Do not use the upstream `install.ps1` or `uninstall.ps1` to maintain this fork.
For uninstall, first stop publishers, preserve the binary, effective config,
resolved database, WAL/SHM files, and complete spool, then remove only the
verified dcg-owned hook entry and fork binary. Upstream uninstall logic targets
its own conventional/legacy paths and does not prove that a custom or
platform-native history location was preserved or removed.

## File locations on Windows

dcg resolves its own config/state via the `dirs` crate (never hardcoded Unix paths):

| Layer | Location |
|-------|----------|
| User config | `%APPDATA%\dcg\config.toml` (and `~/.config/dcg/` is also honored) |
| User allowlist | `%APPDATA%\dcg\allowlist.toml` |
| **System config / allowlist** | The implicit `%ProgramData%\dcg\` layer is ignored on native Windows until dcg can validate ACLs, reparse points, and opened-file identity. An explicitly selected `DCG_CONFIG` or `DCG_ALLOWLIST_SYSTEM_PATH` remains user-trusted. |
| History DB / pending exceptions | Platform config/state directories selected by `dirs`; `DCG_HISTORY_DB` wins. Treat `dcg history spool-status --json` as authoritative for the selected spool. |
| Project config | Automatic `.dcg.toml` discovery is ignored on native Windows until equivalent path validation exists; use `DCG_CONFIG=.dcg.toml` after review for explicit full authority. |
| Project allowlist | `.dcg\allowlist.toml` is inactive unless `DCG_CONFIG` explicitly selects the reviewed repo-root `.dcg.toml`. |

`~`-prefixed paths in config expand from `%USERPROFILE%` (Windows has no `HOME`),
and both `~/` and `~\` are accepted.

## Default protection on Windows

With **no config file**, a fresh Windows install enables these packs (in addition
to the always-on `core.filesystem` / `core.git` and default-on `system.disk`):

- **`windows.filesystem`** (default-on, opt-out with `disabled = ["windows.filesystem"]` or `["windows"]`):
  cmd `del /s`, `rd /s` / `rmdir /s`, `format <drive>:`; PowerShell `Remove-Item
  -Recurse` (with or without `-Force`) and its aliases (`rm`/`del`/`rd`/`ri`/`erase`), `Clear-Content`,
  `Clear-RecycleBin`, and the .NET recursive-delete APIs callable from plain
  PowerShell: `[System.IO.Directory]::Delete($path, $true)` (also the
  `[IO.Directory]` accelerator spelling) and `<DirectoryInfo>.Delete($true)`.
  Whitelists PowerShell `-WhatIf` previews only on
  cmdlets/aliases that honor it, plus deletes scoped to temp dirs.
- **`windows.system`** (default-on, opt-out as above): `vssadmin delete shadows`
  and `wmic shadowcopy delete` (Volume Shadow Copy destruction — a ransomware
  hallmark), `diskpart`, `Format-Volume`, `Clear-Disk`, `Remove-Partition`,
  `Initialize-Disk` / `Reset-PhysicalDisk`, `cipher /w`, `bcdedit /delete`.

Opt-in (registered but off until enabled, on every platform):

- **`windows.misc`**: `reg delete`, `net user|localgroup /delete`, `sc delete`,
  `schtasks /delete`, `wsl --unregister`, `robocopy /MIR`.
- **`windows.powershell`**: registry/provider deletes (`Remove-Item HKLM:\`,
  `Remove-ItemProperty`, `Remove-PSDrive`), `Remove-LocalUser`/`Remove-LocalGroup`,
  `Unregister-ScheduledTask`, `Disable-ComputerRestore`, forced
  `Stop-Computer`/`Restart-Computer`, `Remove-VM`/`Remove-AppxPackage`.

Enable the opt-in packs (e.g. to scan committed `.ps1`/`.cmd` scripts in CI) with
`[packs] enabled = ["windows"]` (whole category) or a specific sub-pack. All
Windows patterns are **case-insensitive** (`RD /S /Q` == `rd /s /q`,
`Remove-Item` == `remove-item`).

`dcg scan` understands PowerShell (`.ps1`/`.psm1`/`.psd1`) and Windows batch
(`.cmd`/`.bat`) scripts in addition to the cross-platform formats.

## Per-agent hook coverage on Windows

Runtime protocol detection is platform-agnostic — every supported agent's hook
wire format is recognized on Windows. The table below describes upstream
installer automation; a fork install must instead merge these entries manually
so they point to the verified fork binary:

| Agent | Config path | Configured by |
|-------|-------------|---------------|
| Codex CLI | `%USERPROFILE%\.codex\hooks.json` | `install.ps1` (automatic full JSON merge, UTF-8 **no BOM**) |
| Claude Code | `%USERPROFILE%\.claude\settings.json` | `install.ps1` (full JSON merge, UTF-8 **no BOM**) |
| Gemini CLI | `%USERPROFILE%\.gemini\settings.json` | `install.ps1` (full JSON merge, UTF-8 **no BOM**) |
| GitHub Copilot CLI | `%COPILOT_HOME%\hooks\dcg.json` or `%USERPROFILE%\.copilot\hooks\dcg.json` | `install.ps1` (automatic user-level JSON merge) when Copilot is detected, or with `-EasyMode` / `-Force`; protects every workspace |
| Cursor IDE | `%USERPROFILE%\.cursor\hooks.json` plus `%USERPROFILE%\.cursor\hooks\dcg-pre-shell.ps1` | `install.ps1` (pure PowerShell bridge; no Python dependency) |
| Hermes Agent | `%USERPROFILE%\.hermes\config.yaml` | `install.ps1` (YAML merge when `powershell-yaml` is available; otherwise prints manual instructions for existing configs) |
| Grok (xAI) | `%USERPROFILE%\.grok\hooks\dcg.json` | `dcg install --grok` (cross-platform) |
| Antigravity (`agy`) | `%USERPROFILE%\.gemini\config\hooks.json` | `dcg install --agy` (cross-platform) |

## Limitations (honest)

- **Codex `unified_exec`**: Codex's `PreToolUse` hooks do not intercept the
  `unified_exec` shell path used by **Codex Desktop / `codex exec` on Windows**
  for `command_execution` events. Commands routed that way are not blocked until
  Codex extends hook coverage upstream
  ([openai/codex#16246](https://github.com/openai/codex/issues/16246)). The simple
  per-tool shell path *is* intercepted. This is upstream, not fixable in dcg.
- **Legacy conhost stderr color**: dcg enables Windows virtual-terminal
  processing for **stdout** at startup, so colored output renders correctly on
  legacy conhost. The blocked-command panel is written to **stderr**; modern
  consoles (Windows Terminal, PowerShell 7, Windows 10 1607+) enable VT for
  stderr automatically, but enabling it on *legacy* conhost's stderr handle would
  require an `unsafe SetConsoleMode`, which this crate forbids
  (`#![forbid(unsafe_code)]`). Set `NO_COLOR=1` for guaranteed plain output.
- **System config layer**: the implicit `%ProgramData%\dcg` layer is ignored on
  native Windows even if that directory exists; an explicitly selected
  `DCG_CONFIG` or `DCG_ALLOWLIST_SYSTEM_PATH` remains user-trusted.
- **History uses stock SQLite behind a durable per-event spool.** Hook
  processes publish immutable, checksummed spool files; only the replay-lock
  owner writes SQLite. The Windows CI stress test
  (`scripts/win_history_concurrency.ps1`) exercises concurrent publishers and
  killed-process recovery. A successful publish means the event is durable,
  even if SQLite materialization remains pending. Publication can still fail
  (for example, disk full or permissions); that failure is logged and never
  changes the block/allow decision. Inspect `dcg history spool-status --json`
  and explicitly replay pending work with
  `dcg history replay-spool --json`.
- **Fuzzing** stays Linux/macOS-only (`cargo-fuzz` does not support `windows-msvc`);
  it does not affect the shipping binary, which builds and tests on `windows-msvc`.
- **No Authenticode signature (decision).** `dcg.exe` is **not** Authenticode
  code-signed, so first-run on Windows may show a SmartScreen *"Windows protected
  your PC"* prompt or an unknown-publisher UAC dialog (choose **More info → Run
  anyway**). This is a deliberate decision, not an oversight:
  - Upstream release artifacts have mandatory **SHA-256 checksums**; starting
    with v0.6.7 they also have long-lived **minisign** sidecars. The upstream
    installer verifies the checksum and, when available, the signature before
    clearing the **Mark-of-the-Web** (`Unblock-File`). Actions-OIDC upstream
    releases can additionally carry a trusted keyless **Sigstore/cosign**
    bundle. These statements do not authenticate a local fork build.
  - This fork has no published release artifact. Authenticate it by the
    approved source commit and the locally recorded candidate/binary SHA-256.
  - An EV/OV Authenticode certificate carries real annual cost + identity-vetting
    overhead that doesn't fit a solo-maintainer, no-outside-contributions project;
    and SmartScreen *reputation* still accrues per-download even once signed, so a
    fresh certificate would not immediately remove the prompt.
  - If Windows demand grows, the lowest-friction path is **Azure Trusted Signing**
    (CI-time signing via `AzureSignTool` in `dist.yml`, verified with
    `signtool verify /pa`); revisit if this fork starts publishing artifacts.
    Today, fork provenance is the approved source commit plus its locally
    recorded binary checksum.

## Test harnesses on Windows

PowerShell ports of the shell E2E suites run on `windows-latest` CI (and locally):

- **`scripts/e2e_test.ps1`** — the full hook suite (`-Verbose`/`-Json`/`-Artifacts`):
  destructive/safe git + `rm` with every flag-ordering / quoting / variable-path /
  `sudo` / absolute-path variant, non-core packs, the **Windows-native pack group**
  (cmd `del`/`rd`/`format`/`reg delete`/`vssadmin`/…, PowerShell `Remove-Item -Recurse`
  with or without `-Force`/`Format-Volume`/…, wrapped `cmd /c`/`iex`/`-EncodedCommand`), and project
  allowlists.
- **`scripts/scan_precommit_e2e.ps1`** / **`scripts/scan_gitdiff_e2e.ps1`** — the
  `dcg scan --staged` and `dcg scan --git-diff <range>` subcommands (exit codes +
  JSON findings against throwaway git repos).
- **`tests/installer/*.ps1`** — per-function unit tests for the install/uninstall
  hook-merge logic (Claude/Codex/Gemini/Copilot/Cursor/Hermes, zip-slip, flags,
  local-source, checksum, agent detection, arch selection).
- **Real-Windows runtime stress (CI-gated):**
  `scripts/win_history_concurrency.ps1` (concurrent history-DB writers + killed-writer
  stale-lock recovery), `scripts/win_pending_exception_concurrency.ps1` (concurrent
  `LockFileEx` pending-exception ops, no sharing violations),
  `scripts/win_color_nocolor.ps1` (no raw ANSI escape leaks under NO_COLOR /
  redirection), `scripts/win_mcp_stdio.ps1` (`dcg mcp-server` stdio handshake with
  no first-read hang), `scripts/win_update_rollback.ps1` (fork rollback refusal
  plus binary immutability), and `scripts/win_interactive_nontty.ps1`
  (interactive prompts never hang in non-TTY mode). The underlying Windows
  rename/copy swap has a native Rust unit test. These run on `windows-latest`
  every build.

Two checks have a residual that genuinely needs human eyes on real consoles and
stay **manual**: (1) **cross-console color rendering** — confirming colors look
correct and no literal `<-[33m` escapes appear in **cmd.exe**, **Windows
PowerShell**, and **Windows Terminal** (the escape-leak / NO_COLOR stripping
invariant behind it is automated above; the hand-written-escape paths are
unit-tested); and (2) **interactive keyboard navigation** — `Select` arrow-keys +
Enter, `Confirm` y/n, and Ctrl-C cancel in those same consoles (the non-TTY
no-hang / suppression invariant behind it is automated above).

**`scripts/e2e_destructive_equivalents.sh` stays Linux-only (by design).** That
1000-line harness is the source-of-truth for the Unix *recursive-force-delete
equivalence* epic; it exercises the same cross-platform binary, and the
Windows-relevant equivalence it would re-check — `rm -rf` flag orderings, quoting,
quoted/absolute binary paths, variable paths — is already asserted by
`e2e_test.ps1`'s destructive-`rm` and Windows-native scenario groups. Porting it
verbatim would duplicate that coverage without adding Windows-specific value, so it
is intentionally not ported.

## Troubleshooting

- **`dcg` not found after the source-build install**: the hook uses the verified
  absolute path and does not require `PATH`. For interactive administration,
  invoke `%USERPROFILE%\.local\bin\dcg.exe` explicitly or add that directory to
  the User `PATH` yourself.
- **Fork updates:** `dcg update --check` only checks upstream releases; bare
  update and updater-managed rollback refuse. Windows decommission must happen
  after dcg.exe exits by running a pinned upstream PowerShell installer
  directly; it can be restricted by AppLocker / Constrained Language Mode.
- **Upstream signatures are not fork provenance**: `cosign`, minisign, and
  upstream installer flags apply only to upstream release artifacts. This fork
  is verified by approved source commit and locally recorded SHA-256.
- **Plain output**: `NO_COLOR=1`, `DCG_NO_COLOR=1`, or piping to a file disables
  all color/escape output.

See also: [README pack list](../README.md#modular-pack-system),
[Codex integration notes](codex-integration.md).

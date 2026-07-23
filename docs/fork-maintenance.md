# Maintaining the Blueprint dcg fork

This is the operator runbook for the custom distribution at
`blueprint-audiences/destructive_command_guard`. Read
[ADR 003](adr-003-stock-sqlite-history-spool.md) first for the design and data
compatibility contract.

## What identifies this build

The maintained branch is `fix/vanilla-sqlite-history-spool`. A valid fork build
has all of these markers:

- `Cargo.toml` contains `[package.metadata.dcg-distribution]` with
  `id = "blueprint-audiences/destructive_command_guard"`.
- Its `upstream-base-version` and `src/update.rs::UPSTREAM_BASE_VERSION` both
  name the reviewed upstream release on which the fork is based.
- `Cargo.toml` uses `rusqlite` with `features = ["backup", "bundled"]` and has
  no `fsqlite` dependency.
- `dcg --version` prints the machine-readable package version on stdout and a
  human-readable `Distribution: blueprint-audiences/destructive_command_guard`
  line on stderr.
- A mutating `dcg update` refuses before network or installer work. Upstream
  checks such as `dcg update --check` remain available.

Record the source commit and binary SHA-256 in any installation or incident
note. A version string alone is not enough to identify a fork artifact.

## Build and install the fork

There are no published fork release artifacts. Build from a reviewed immutable
commit and never pipe an upstream installer into a shell for this distribution.

```bash
set -euo pipefail
approved_sha=APPROVED_FULL_COMMIT_SHA
git fetch origin fix/vanilla-sqlite-history-spool
git cat-file -e "$approved_sha^{commit}"
git checkout --detach "$approved_sha"
test "$(git rev-parse HEAD)" = "$approved_sha"
test -z "$(git status --porcelain)"
cargo build --locked --release
./target/release/dcg --version
shasum -a 256 target/release/dcg
```

Replace `APPROVED_FULL_COMMIT_SHA` with a reviewed 40-character commit ID. Do
not build a moving branch name. A clean detached checkout makes the source
identity independently checkable; record both that ID and the resulting
checksum.

Before replacing a live Codex hook, prove the candidate independently:

```bash
set -euo pipefail
smoke_root="$(mktemp -d)"
smoke_config="$smoke_root/config.toml"
smoke_db="$smoke_root/history.db"
smoke_pending="$smoke_root/pending-exceptions.jsonl"
smoke_allow_once="$smoke_root/allow-once.jsonl"
source_sha="$(git rev-parse HEAD)"
live="$HOME/.local/bin/dcg"
candidate="$HOME/.local/bin/dcg.blueprint-candidate-$source_sha"
candidate_checksum="$candidate.sha256"
test ! -e "$candidate"
test ! -e "$candidate_checksum"
install -d -m 0755 "$HOME/.local/bin"
install -m 0755 target/release/dcg "$candidate"
shasum -a 256 "$candidate" >"$candidate_checksum"
case "$(uname -s)" in
  Darwin) system_config=/private/etc/dcg/config.toml ;;
  *) system_config=/etc/dcg/config.toml ;;
esac
if test -e "$system_config"; then
  echo "independent smoke requires an isolated host without $system_config" >&2
  exit 1
fi
printf '[general]\nself_heal_hook = false\ncheck_updates = false\n[history]\nenabled = true\nredaction_mode = "pattern"\n' >"$smoke_config"
(
cd "$smoke_root"

run_smoke_dcg() {
  env -u DCG_HISTORY_DISABLED \
    -u DCG_HISTORY_ENABLED \
    -u DCG_HISTORY_REDACTION_MODE \
    -u DCG_PACKS \
    -u DCG_DISABLE \
    -u DCG_CUSTOM_PATHS \
    -u DCG_POLICY_DEFAULT_MODE \
    -u DCG_POLICY_OBSERVE_UNTIL \
    -u DCG_SELF_HEAL_HOOK \
    -u DCG_ALLOW_ONCE_SECRET \
    -u DCG_SESSION_ID \
    -u DCG_BYPASS \
    DCG_NO_SELF_HEAL=1 \
    DCG_NO_UPDATE_CHECK=1 \
    DCG_CONFIG="$smoke_config" \
    DCG_HISTORY_DB="$smoke_db" \
    DCG_PENDING_EXCEPTIONS_PATH="$smoke_pending" \
    DCG_ALLOW_ONCE_PATH="$smoke_allow_once" \
    XDG_CONFIG_HOME="$smoke_root/xdg-config" \
    DCG_ALLOWLIST_SYSTEM_PATH="$smoke_root/system-allowlist.toml" \
    "$candidate" "$@"
}

printf '%s\n' '{"session_id":"fork-smoke","turn_id":"allow-1","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git status"},"tool_use_id":"allow-1"}' \
  | run_smoke_dcg >"$smoke_root/allow.stdout" 2>"$smoke_root/allow.stderr"
printf '%s\n' '{"session_id":"fork-smoke","turn_id":"deny-1","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git reset --hard HEAD~1"},"tool_use_id":"deny-1"}' \
  | run_smoke_dcg >"$smoke_root/deny.stdout" 2>"$smoke_root/deny.stderr"

run_smoke_dcg history replay-spool --json >"$smoke_root/replay.json"
run_smoke_dcg history stats --json >"$smoke_root/stats.json"
run_smoke_dcg history check --strict --json >"$smoke_root/check.json"

jq -e '.lock_busy == false and .pending == 0 and .quarantined == 0 and .deferred == 0' \
  "$smoke_root/replay.json"
jq -e '.total_commands == 2 and .outcomes.allowed == 1 and .outcomes.denied == 1' \
  "$smoke_root/stats.json"
test ! -s "$smoke_root/allow.stdout"
jq -e '.hookSpecificOutput.permissionDecision == "deny"' "$smoke_root/deny.stdout"

if run_smoke_dcg update --version not-a-semver --force \
    >"$smoke_root/update.stdout" 2>"$smoke_root/update.stderr"; then
  echo "fork updater guard unexpectedly allowed replacement" >&2
  exit 1
fi
grep -F 'blueprint-audiences/destructive_command_guard' "$smoke_root/update.stderr"
grep -F -- '--allow-upstream' "$smoke_root/update.stderr"
if grep -Eiq 'download|installing' "$smoke_root/update.stdout" "$smoke_root/update.stderr"; then
  echo "fork updater guard ran after download/install work began" >&2
  exit 1
fi
)
```

The final command must refuse and name the fork plus `--allow-upstream`; it must
not say that it is downloading anything. The preceding checks are a real
hook-mode history smoke, not `spool-status` or `dcg test`: they prove one allow
and one deny were durably published and materialized exactly once.

Install by staging in the destination filesystem and retaining the previous
binary under a unique name. Adapt paths for the platform and hook config; on
the maintained macOS installation the live path is `~/.local/bin/dcg`.

```bash
set -euo pipefail
source_sha="$(git rev-parse HEAD)"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
live="$HOME/.local/bin/dcg"
candidate="$HOME/.local/bin/dcg.blueprint-candidate-$source_sha"
candidate_checksum="$candidate.sha256"
backup="$HOME/.local/share/dcg-fork/backups/dcg-before-blueprint-$stamp"
receipt="$HOME/.local/share/dcg-fork/installations/dcg-$source_sha-$stamp.sha256"
test -x "$candidate"
test -f "$candidate_checksum"
test ! -e "$backup"
test ! -e "$receipt"
expected_sha="$(awk 'NR == 1 {print $1}' "$candidate_checksum")"
actual_sha="$(shasum -a 256 "$candidate" | awk '{print $1}')"
test "$actual_sha" = "$expected_sha"
install -d -m 0755 "$HOME/.local/share/dcg-fork/backups" \
  "$HOME/.local/share/dcg-fork/installations"
"$candidate" --version
shasum -a 256 "$candidate"
if test -e "$live"; then
  cp -p "$live" "$backup"
  cmp "$live" "$backup"
fi
mv "$candidate_checksum" "$receipt"
mv -f "$candidate" "$live"
```

The live binary remains present until the final same-filesystem rename, which
atomically replaces it on Unix. The conditional supports a first install. A
failed backup or comparison stops before replacement, and a unique backup path
is mandatory.

For Codex, inspect `~/.codex/hooks.json` without rewriting it. The dcg-owned
entry must resolve to the absolute `live` path; an existing command such as
`umask 077 && exec /Users/name/.local/bin/dcg` is valid. This check must find
exactly one matching command:

```bash
jq -e --arg live "$live" --arg wrapped "umask 077 && exec $live" '
  def is_dcg_command:
    type == "string" and
    test("(^|[[:space:]/\\\\\"\\u0027])dcg(\\.exe)?($|[[:space:]\"\\u0027])"; "i");
  ([
    .hooks.PreToolUse[]?
    | .hooks[]?
    | select(.type == "command")
    | .command
    | select(is_dcg_command)
  ] | length == 1) and
  ([
    .hooks.PreToolUse[]?
    | select(.matcher == "Bash")
    | .hooks[]?
    | select(.type == "command")
    | .command
    | select(. == $live or . == $wrapped)
  ] | length == 1
  )
' \
  "$HOME/.codex/hooks.json"
```

On a first install, merge (do not overwrite) a dcg-owned entry with this shape,
substituting the absolute fork binary path and preserving every coexisting
hook:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "umask 077 && exec /absolute/path/to/dcg"
          }
        ]
      }
    ]
  }
}
```

Validate the merged file with `jq empty ~/.codex/hooks.json`, rerun the exact
path check, then open Codex `/hooks` once and trust the hook. The upstream
installer is not an acceptable way to perform this merge for the fork.

After the swap, set `fork_dcg="$live"`, repeat `"$fork_dcg" --version`, record
the installed checksum, and run the updater-refusal probe through that exact
path. Then use a temporary
`DCG_HISTORY_DB` for an end-to-end history smoke before touching production
history.

## Inspect and drain history

Set and verify the installed absolute path in every maintenance shell. Do not
fall back to a PATH-resolved `dcg`:

```bash
fork_dcg="$HOME/.local/bin/dcg"
test -x "$fork_dcg"
"$fork_dcg" --version
```

Path precedence is a nonempty `DCG_HISTORY_DB`, then
`[history].database_path`, then the platform default chosen by `dirs` (with an
existing `~/.config/dcg` honored first). A relative configured path is resolved
against each process's current working directory and can make an admin command
touch a different database than a hook. Use an absolute `DCG_HISTORY_DB` for
maintenance and confirm the reported spool path before copying or replaying.
The spool path is the resolved database path plus `.spool`.

`spool-status` does not open or migrate SQLite:

```bash
"$fork_dcg" history spool-status --json
```

Its JSON `path` is authoritative for the spool selected by that process and the
command does not open SQLite.

Before any snapshot, migration, stuck-spool recovery, or upstream
decommission, stop every Codex/Claude/other agent session that can invoke the
hook. Verify that no dcg processes remain and perform the maintenance from one
trusted terminal. Do not copy a live spool while publishers or a replayer may
be changing it.

Once writers are quiescent, make an external copy of the resolved database and
any `-wal`, `-shm`, and entire `.spool` siblings. A pre-v7 migration also writes
a raw `history.db.pre-v<found>-<timestamp>-<nonce>.bak`, but that automatic file
is not a substitute for an operator snapshot of all live state.

To replay all durable events:

```bash
"$fork_dcg" history replay-spool --json
"$fork_dcg" history spool-status --json
"$fork_dcg" history check --strict --json
```

Do not treat exit 0 from `replay-spool` alone as success. If `lock_busy` is
true, another replayer owns the lock; retry after it exits. Completion requires
`lock_busy = false`, `pending = 0`, `deferred = 0`, no unexpected increase in
`quarantined`, and a successful strict database check. `check --strict` is an
administrative write-capable path: it drains and may migrate before checking,
so it is not a harmless first inspection of an unsnapshotted legacy database.

Never automatically remove quarantine files. Preserve each `.bad` event and
its `.reason` sidecar for diagnosis. There is no aggregate spool byte limit;
monitor disk use as well as counts.

For a production install where history is required, prove the effective
configuration rather than assuming the default (history defaults off). After
the quiescent snapshot and binary swap, record `total_commands`, feed one known
safe Codex hook payload directly to the installed absolute path from the same
working directory/environment as Codex, replay, and require the count to rise
by exactly one with `lock_busy = false`, zero pending/deferred events, and no
new quarantine. This observed delta is the final proof that
`[history] enabled = true` is effective for the deployed hook.

## Bring in an upstream release

The remote layout should be:

```text
origin    git@github.com:blueprint-audiences/destructive_command_guard.git
upstream  https://github.com/Dicklesworthstone/destructive_command_guard.git
```

Never push to `upstream` and never rewrite the published maintenance branch.
Start from a clean `fix/vanilla-sqlite-history-spool`, fetch both remotes,
record the old fork tip and base under named refs, then create a disposable
integration branch. Replace the example version with the selected release:

```bash
set -euo pipefail
selected_tag=v0.6.10
version="${selected_tag#v}"
test -z "$(git status --porcelain)"
test "$(git branch --show-current)" = "fix/vanilla-sqlite-history-spool"
git fetch origin fix/vanilla-sqlite-history-spool
test "$(git rev-parse HEAD)" = \
  "$(git rev-parse origin/fix/vanilla-sqlite-history-spool)"
selected_ref="refs/tags/dcg-upstream-$version"
if git show-ref --verify --quiet "$selected_ref"; then
  echo "local verification ref already exists: $selected_ref" >&2
  exit 1
fi
git fetch upstream "refs/tags/$selected_tag:$selected_ref"
fork_tip_before="$(git rev-parse HEAD)"
upstream_tip_selected="$(git rev-parse "$selected_ref^{commit}")"
upstream_base_before="$(git merge-base HEAD "$upstream_tip_selected")"
git log --oneline --decorate -12 "$selected_ref"
git branch "preserve/fork-before-$version" "$fork_tip_before"
git switch -c "integrate/upstream-$version"
git diff --stat "$upstream_base_before..$upstream_tip_selected"
git merge --no-ff --no-commit "$upstream_tip_selected"
```

The selected tag, not moving `upstream/main`, is the integration input. Review
its changes to history, SQLite, CLI updates, installers, and schema versions
before completing the merge. Resolve conflicts on the integration branch, then
inspect `git status --short`, `git diff --cached --stat`, and the staged diff.
Keep the merge pending while updating fork metadata and running the complete
gate below. The final commit step includes both the selected upstream tree and
the fork metadata in one ancestry-preserving merge commit.

Update the package fork version, Cargo metadata `upstream-base-version`, and
`src/update.rs::UPSTREAM_BASE_VERSION` to the selected release, incrementing the
fork suffix. Then inspect the complete integration delta and run:

```bash
set -euo pipefail
selected_tag=v0.6.10
version="${selected_tag#v}"
selected_ref="refs/tags/dcg-upstream-$version"
fork_tip_before="$(git rev-parse "preserve/fork-before-$version")"
test "$(git branch --show-current)" = "integrate/upstream-$version"
test "$(git rev-parse MERGE_HEAD)" = "$(git rev-parse "$selected_ref^{commit}")"
git add -u
test -z "$(git ls-files --others --exclude-standard)"
git diff --quiet
git diff --cached --stat "$fork_tip_before"
git diff --cached "$fork_tip_before" -- Cargo.toml Cargo.lock src/history src/update.rs src/cli.rs \
  .github/workflows .github/actions install.sh install.ps1 scripts
grep -Eq "^version = \"$version-blueprint\\.spool\\.[0-9]+\"$" Cargo.toml
grep -F "upstream-base-version = \"$version\"" Cargo.toml
grep -F "UPSTREAM_BASE_VERSION: &str = \"$version\"" src/update.rs
rg -n 'dcg-distribution|blueprint-audiences/destructive_command_guard' Cargo.toml src
rg -n 'upstream-base-version|UPSTREAM_BASE_VERSION' Cargo.toml src/update.rs
rg -n 'rusqlite|fsqlite' Cargo.toml Cargo.lock
rg -n 'allow-upstream' src tests README.md docs
cargo fmt --all -- --check
cargo check --all-targets
cargo check --all-targets --no-default-features
cargo clippy --all-targets -- -D warnings
cargo test history:: --lib
cargo test --test test_command test_fork_update_requires_explicit_upstream_consent_before_network_io -- --exact
```

Also run the migration fixture, spool concurrency/crash tests, Codex hook
protocol tests, and history E2E explicitly:

```bash
set -euo pipefail
cargo test authentic_fsqlite_0_1_17_v6_database_migrates_to_stock_sqlite --lib
cargo test --test codex_hook_protocol codex_deny_writes_history_entry_on_normal_exit
cargo test --test codex_hook_protocol codex_rapid_fire_denies_all_persist_to_history
tests/e2e/run_history_e2e.sh
```

After every local gate passes, finish and verify the merge commit:

```bash
set -euo pipefail
selected_tag=v0.6.10
version="${selected_tag#v}"
selected_ref="refs/tags/dcg-upstream-$version"
test "$(git branch --show-current)" = "integrate/upstream-$version"
test "$(git rev-parse MERGE_HEAD)" = "$(git rev-parse "$selected_ref^{commit}")"
git diff --quiet
test -z "$(git ls-files --others --exclude-standard)"
git commit -m "Merge upstream $selected_tag into Blueprint dcg fork"
test -z "$(git status --porcelain)"
git merge-base --is-ancestor "$selected_ref" HEAD
```

Native Windows acceptance additionally runs
`scripts/win_history_concurrency.ps1`. Build a release candidate and repeat the
install verification above. Do not push the integration branch or open a PR
until the workflow/action review below is bound to the exact commit; opening a
same-repository PR can itself start secret-bearing workflows.

Verify the current GitHub Actions trigger before relying on hosted CI. This
fork's feature-branch pushes do not satisfy the main push filters, so dispatch
both workflows for the integration ref (or use an eligible PR) and inspect the
runs. A same-repository `workflow_dispatch` can receive repository secrets, so
independently review every workflow, local action, installer, and invoked script
in the integration diff first. Bind that approval to the exact integration
commit in `workflow_reviewed_sha`:

```bash
set -euo pipefail
selected_tag=v0.6.10
version="${selected_tag#v}"
integration_branch="integrate/upstream-$version"
fork_tip_before="$(git rev-parse "preserve/fork-before-$version")"
test "$(git branch --show-current)" = "$integration_branch"
test -z "$(git status --porcelain)"
integration_sha="$(git rev-parse HEAD)"
git diff "$fork_tip_before..$integration_sha" -- \
  .github/workflows .github/actions install.sh install.ps1 scripts
workflow_reviewed_sha=REVIEWED_FULL_COMMIT_SHA
test "$workflow_reviewed_sha" = "$integration_sha"
git push -u origin "$integration_branch"
dispatch_boundary="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
gh workflow run ci.yml --ref "$integration_branch"
gh workflow run history-e2e.yml --ref "$integration_branch"

find_dispatched_run() {
  local workflow="$1" run_id
  for _ in $(seq 1 60); do
    run_id="$(gh run list --workflow "$workflow" --branch "$integration_branch" \
      --event workflow_dispatch --limit 20 --json databaseId,headSha,createdAt \
      --jq "[.[] | select(.headSha == \"$integration_sha\" and .createdAt >= \"$dispatch_boundary\")] | first | .databaseId // empty")"
    if test -n "$run_id"; then
      printf '%s\n' "$run_id"
      return 0
    fi
    sleep 2
  done
  return 1
}

ci_run_id="$(find_dispatched_run ci.yml)"
history_run_id="$(find_dispatched_run history-e2e.yml)"
test -n "$ci_run_id"
test -n "$history_run_id"
gh run watch "$ci_run_id" --exit-status
gh run watch "$history_run_id" --exit-status
gh run view "$ci_run_id"
gh run view "$history_run_id"
```

Only after both `gh run watch --exit-status` commands succeed, open a PR whose
base is `fix/vanilla-sqlite-history-spool` and whose head is the reviewed
integration branch. Never force-push either branch. Then require the PR's own
checks and land it with GitHub's **Create a merge commit** method, never squash
or rebase merge:

```bash
set -euo pipefail
reviewed_sha=REVIEWED_FULL_COMMIT_SHA
selected_tag=v0.6.10
version="${selected_tag#v}"
test "$(gh pr view --json baseRefName --jq .baseRefName)" = \
  "fix/vanilla-sqlite-history-spool"
test "$(gh pr view --json headRefName --jq .headRefName)" = \
  "integrate/upstream-$version"
test "$(gh pr view --json headRefOid --jq .headRefOid)" = "$reviewed_sha"
gh pr checks --watch
test "$(gh pr view --json baseRefName --jq .baseRefName)" = \
  "fix/vanilla-sqlite-history-spool"
test "$(gh pr view --json headRefName --jq .headRefName)" = \
  "integrate/upstream-$version"
gh pr merge --merge --match-head-commit "$reviewed_sha"
```

Then prove the published branch retained the selected upstream ancestry:

```bash
set -euo pipefail
selected_tag=v0.6.10
version="${selected_tag#v}"
selected_ref="refs/tags/dcg-upstream-$version"
git fetch origin fix/vanilla-sqlite-history-spool
git merge-base --is-ancestor \
  "$selected_ref" origin/fix/vanilla-sqlite-history-spool
```

## Update behavior

- `dcg update --check` and background notices query upstream. A notice means
  “review and integrate an upstream release,” not “replace the binary.”
- A bare mutating `dcg update`, including `--force` or an explicit version,
  refuses before it downloads an installer.
- On Unix, `dcg update --allow-upstream` is intentionally destructive to the
  fork installation. It passes a pinned release tag to the upstream installer
  and does not forward the consent flag. Windows refuses this from a running
  executable and requires the pinned, verified procedure below.
- Before any upstream hook is allowed to start, its effective history must be
  disabled or pointed at a distinct, fresh, disposable absolute database path.
  Never point an upstream/v6 process at the preserved v7 database or spool.
  Neither isolation choice preserves required continuous history, so it is not
  an acceptable steady state. If continuous history is required, do not
  decommission until upstream can read schema v7 and replay this spool.
- An update-result cache written by a different running version is ignored, so
  an install or rollback cannot reuse a stale comparison.
- `dcg update --rollback` is disabled on the custom distribution. Its legacy
  backup metadata carries neither distribution provenance nor a checksum, so it
  cannot safely select a fork binary. Retain and verify the explicit pre-swap
  backup described above.

### Pinned Windows upstream retirement

This is a fork-retirement procedure, not a fork update. First quiesce every
writer, snapshot the database/WAL/SHM/spool, close every `dcg.exe`, and isolate
upstream history as required above. Then choose a reviewed upstream release and
verify the release-published installer checksum before executing it:

```powershell
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion -lt [version]'7.4') { throw 'PowerShell 7.4+ is required' }
$PSNativeCommandUseErrorActionPreference = $false
[Net.ServicePointManager]::SecurityProtocol = `
  [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$Tag = 'vX.Y.Z'
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ([guid]::NewGuid())
New-Item -ItemType Directory -Path $TempDir | Out-Null
$Script = Join-Path $TempDir 'install.ps1'
$Checksum = Join-Path $TempDir 'install.ps1.sha256'
$ReleaseBase = "https://github.com/Dicklesworthstone/destructive_command_guard/releases/download/$Tag"
Invoke-WebRequest "$ReleaseBase/install.ps1" -OutFile $Script -UseBasicParsing
Invoke-WebRequest "$ReleaseBase/install.ps1.sha256" -OutFile $Checksum -UseBasicParsing
$Expected = ((Get-Content -Raw $Checksum).Trim() -split '\s+')[0]
$Actual = (Get-FileHash $Script -Algorithm SHA256).Hash
if ($Actual -ne $Expected) { throw 'upstream installer checksum mismatch' }
pwsh -NoProfile -ExecutionPolicy Bypass -File $Script -Version $Tag -Verify
if ($LASTEXITCODE -ne 0) { throw 'upstream installer failed' }
```

Record the selected tag, expected checksum, and actual checksum. Do not use a
moving `main` URL or pipe downloaded source directly into PowerShell.

## Rollback and recovery

Treat these as three different operations:

1. **Source rollback:** preserve the current published tip, then check out a
   previously reviewed fork commit detached or on a new recovery branch. Rerun
   the full verification gate and build a new candidate. Do not reset or
   force-push the published maintenance branch. This does not change installed
   data.
2. **Binary rollback:** replace the hook executable with a retained binary that
   understands the current history schema and spool format. Verify its commit,
   checksum, distribution identity, updater guard, hook protocol, and history
   smoke before declaring recovery.
3. **History rollback:** restore or inspect data separately. Never overwrite the
   only v7 database or spool. Work on copies and preserve the current database,
   `-wal`, `-shm`, `.spool`, and quarantine state together.

An upstream/v6 binary rejects schema v7 and cannot replay this spool. The old
upstream binary saved during the first fork install is therefore not a
steady-state history-capable rollback. In an emergency it may protect the hook
only with an effective `history.enabled = false` or a distinct disposable
database path, isolated from the preserved v7 state. Any v6 history writes
create an unsupported divergent history. This is a short-lived emergency
guardrail, not an acceptable operating state; return to a verified fork build
to restore required history operation. If a v6 database is needed for forensic
comparison, use a copy of the matching automatic pre-v`<found>` `.bak`, never
the live v7 file.

For a stuck spool, first stop every publisher/replayer and preserve a
filesystem copy of the database, WAL/SHM, and complete spool. Confirm the
absolute `spool-status.path`, inspect quarantine reasons, then run exhaustive
replay from one maintenance process. Future-format events must stay deferred
for a newer binary. Invalid events must stay quarantined for manual analysis.
Do not edit event envelopes or fabricate replacement IDs.

## Handoff checklist

Every fork maintenance handoff should state:

- fork branch, source commit, upstream base, and whether the branch was pushed;
- release binary SHA-256 and exact installed path;
- hook config path and the exact executable it invokes;
- previous-binary backup path and checksum;
- production database/spool snapshot path, if a migration was allowed;
- `spool-status`, replay, strict-check, allow/deny hook, and updater-guard
  results;
- any `lock_busy`, pending, deferred, or quarantined state still requiring
  attention.

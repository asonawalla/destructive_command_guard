# ADR 003: Stock SQLite history with a durable per-event spool

- Status: Accepted
- Date: 2026-07-22
- Distribution: `blueprint-audiences/destructive_command_guard`
- Implementation commit: `8d5b603da500988b5bc95264db36342f867fbc3b`

## Context

The upstream history implementation used `fsqlite` (FrankenSQLite) to let many
short-lived hook processes write one database concurrently. In our installed
Codex workload, history became unreliable. The preserved regression fixture in
`tests/fixtures/fsqlite-0.1.17-history-v6.db.gz.b64` demonstrates one concrete
portability failure: an unmodified upstream v6 database contains FTS catalog
state that stock SQLite reports as malformed.

History cannot simply be disabled. It is operational evidence for decisions
made by a destructive-command guard. At the same time, logging must never
change whether the guard allows or denies a command. We therefore need durable
multi-process intake without concurrent application writers sharing SQLite.

## Decision

Use the upstream SQLite file format through `rusqlite` with its `bundled`
feature. Each hook process writes one immutable spool file per event. A single
OS-lock owner recovers spool state and materializes events into SQLite.

The accepted write path is:

1. History remains opt-in. When enabled, redact the command before it reaches
   durable storage.
2. Serialize a versioned event envelope with a random 128-bit event ID, payload
   length, and SHA-256 digest. Refuse payloads larger than 1 MiB.
3. Create a private, uniquely named `.tmp` file, write the full envelope, and
   `fsync` it.
4. Publish it with a create-only atomic move to the predictable
   `<event-id>.ready` name. Existing ready files are never overwritten.
5. Opportunistically acquire `replay.lock`. Only its owner opens the database
   for replay and writes SQLite. Hook replay is bounded to 64 candidates;
   administrative replay is exhaustive.
6. Insert the event ID and digest transactionally. A replay after a crash is
   idempotent: the same ID and digest is exactly once, while a digest mismatch
   is quarantined.
7. Remove the `.processing` file only after the SQLite commit. If the process
   dies after commit but before unlink, the next replay recognizes the already
   materialized ID and completes cleanup.

Successful publication means durable spool acceptance, not immediate SQLite
materialization. SQLite trouble after publication leaves the event pending.
Publication itself can still fail because of disk exhaustion, permissions, or
an I/O error. That error is logged but does not alter the allow/deny decision,
so this design does not promise unconditional losslessness.

## Recovery contract

- A valid `.tmp` is promoted to `.ready`; an incomplete unpublished temp file
  is discarded.
- A `.processing` file is a replay candidate and is safe to retry.
- Invalid, oversized, tampered, colliding, or permanently constraint-invalid
  events move to `quarantine/` with a reason sidecar.
- A future spool format is deferred in place. Older code must not misclassify
  it as corruption.
- Quarantine is evidence. Nothing automatically deletes it.
- `dcg history replay-spool --json` can exit successfully with
  `"lock_busy": true`; operators must inspect `lock_busy`, `pending`,
  `deferred`, and `quarantined`, not only the process status.
- The spool currently has a per-event 1 MiB limit but no aggregate byte cap.
  Pending and quarantined counts must therefore be monitored.

The spool is adjacent to the configured database. For example,
`~/.config/dcg/history.db` uses `~/.config/dcg/history.db.spool/` with
`pending/`, `quarantine/`, `replay.lock`, and `publish.lock` beneath it.
`DCG_HISTORY_DB` changes both the database and corresponding spool location.

## Migration and compatibility

Opening a pre-v7 database for a write-capable history operation creates a raw
online-backup image named like
`history.db.pre-v<found>-<timestamp>-<nonce>.bak` before modifying legacy FTS
state (for the current upstream input, `<found>` is `6`).
Migration preserves canonical rows, their IDs, and foreign-key relationships,
then rebuilds derived FTS tables with stock SQLite and records schema v7.

An upstream or other v6 binary rejects the newer v7 schema and does not know
how to consume this fork's spool. Downgrading only the executable is therefore
not a history rollback. Preserve the v7 database and spool, and follow the
separate binary, source, and history procedures in
[`fork-maintenance.md`](fork-maintenance.md#rollback-and-recovery).

## Consequences

Benefits:

- The on-disk database is standard SQLite and can use ordinary SQLite tooling.
- SQLite has one application writer at a time, removing cross-process writer
  concurrency from the database layer.
- Hook crashes before, during, and after replay have explicit recovery states.
- Event IDs and digests make duplicate replay and collisions observable.

Costs:

- This is a maintained fork until upstream adopts an equivalent design.
- Spool capacity and quarantine require operational attention.
- Analytics may lag durable acceptance while events wait for replay.
- Upstream releases require an ancestry-preserving integration merge,
  verification, and a local rebuild.

## Retirement criteria

Retire the fork only after upstream ships an equivalent stock-SQLite,
single-writer intake design (or another design that satisfies every recovery
invariant above), can open existing schema-v7 databases, can drain existing v1
spool events without loss or duplication, and passes the authentic v6 migration
fixture plus concurrency/crash tests. Retirement also requires an explicit
operator decision and a snapshot-backed migration rehearsal; an upstream
version number alone is not sufficient.

## Rejected alternatives

- Disable history: loses required audit evidence.
- Keep retrying concurrent `fsqlite` writes: does not address the observed
  file-format/FTS portability problem and leaves writer coordination inside an
  immature database implementation.
- Put every event into one shared journal file: reintroduces a multi-process
  append/rotation/recovery coordination point.
- One long-lived daemon: adds lifecycle and availability dependencies to a
  latency-sensitive hook. Per-event files plus OS locks retain a local,
  self-recovering design.

## Verification anchors

The invariants are executable in:

- `src/history/spool.rs` unit tests for parallel publication, crash points,
  temp/processing recovery, collision/tamper quarantine, future-version
  deferral, and exact-once replay.
- `src/history/schema.rs` migration tests, including the authentic upstream
  `fsqlite 0.1.17` v6 fixture and its pre-migration backup.
- `scripts/win_history_concurrency.ps1` for native Windows concurrency and
  killed-writer recovery.
- `tests/codex_hook_protocol.rs` for history persistence across Codex allow and
  deny responses.

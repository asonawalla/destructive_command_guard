//! Crash-safe, per-event history spool.
//!
//! Hook processes only publish immutable files. A single lock owner replays
//! those files into SQLite, so SQLite never has competing DCG writers.

use super::{CommandEntry, HistoryDb, HistoryError};
use atomicwrites::move_atomic;
use fs2::FileExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"DCGHSP01";
const FORMAT_VERSION: u16 = 1;
const HEADER_LEN: usize = 8 + 2 + 16 + 4 + 32;
const MAX_PAYLOAD_LEN: usize = 1024 * 1024;
const HOOK_REPLAY_LIMIT: usize = 64;

#[derive(Clone, Debug)]
pub struct HistorySpool {
    db_path: PathBuf,
    root: PathBuf,
    pending: PathBuf,
    quarantine: PathBuf,
    lock_path: PathBuf,
    publish_lock_path: PathBuf,
}

/// RAII guard for administrative SQLite operations that must not overlap the
/// spool replayer. The OS releases the lock if the process exits.
pub struct HistoryReplayGuard {
    _lock: File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogReceipt {
    pub event_id: String,
    pub materialized: bool,
    pub pending: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DrainReport {
    pub materialized: usize,
    pub quarantined: usize,
    pub discarded_temporary: usize,
    pub deferred: usize,
    pub pending: usize,
    pub lock_busy: bool,
}

#[derive(Debug)]
struct SpoolEvent {
    event_id: [u8; 16],
    digest: [u8; 32],
    entry: CommandEntry,
}

#[derive(Debug)]
enum DecodeError {
    FutureVersion,
    Invalid(&'static str),
}

#[derive(Debug)]
enum MaterializeOutcome {
    Materialized,
    Constraint(Box<SpoolEvent>),
    DigestMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayFailpoint {
    None,
    #[cfg(test)]
    AfterCommitBeforeUnlink,
}

impl HistorySpool {
    #[must_use]
    pub fn for_db(db_path: PathBuf) -> Self {
        let mut root = db_path.as_os_str().to_os_string();
        root.push(".spool");
        let root = PathBuf::from(root);
        Self {
            db_path,
            pending: root.join("pending"),
            quarantine: root.join("quarantine"),
            lock_path: root.join("replay.lock"),
            publish_lock_path: root.join("publish.lock"),
            root,
        }
    }

    /// Write and durably publish one immutable event.
    pub fn publish(&self, entry: &CommandEntry) -> Result<String, HistoryError> {
        self.ensure_layout()?;
        let publish_lock = open_private_lock_file(&self.publish_lock_path)?;
        FileExt::lock_shared(&publish_lock)?;

        let event_id = rand::random::<[u8; 16]>();
        let event_hex = hex_bytes(&event_id);
        let payload = serde_json::to_vec(entry).map_err(invalid_data)?;
        if payload.len() > MAX_PAYLOAD_LEN {
            return Err(HistoryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "history event exceeds the 1 MiB spool limit",
            )));
        }
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let nonce = hex_bytes(&rand::random::<[u8; 16]>());
        let temp_path = self.pending.join(format!("{event_hex}-{nonce}.tmp"));
        let ready_path = self.pending.join(format!("{event_hex}.ready"));

        let mut file = create_new_private_file(&temp_path)?;
        file.write_all(MAGIC)?;
        file.write_all(&FORMAT_VERSION.to_le_bytes())?;
        file.write_all(&event_id)?;
        let payload_len = u32::try_from(payload.len()).map_err(|_| {
            HistoryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "history event payload length overflow",
            ))
        })?;
        file.write_all(&payload_len.to_le_bytes())?;
        file.write_all(&digest)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);

        // This is an exclusive atomic move: an existing destination is never
        // overwritten. The crate also syncs parent directories on Unix and
        // requests write-through semantics on Windows.
        move_atomic(&temp_path, &ready_path)?;
        drop(publish_lock);
        Ok(event_hex)
    }

    /// Publish first, then opportunistically let this process replay a bounded
    /// number of events. Once publish succeeds, later replay trouble is not
    /// reported as data loss: the immutable event remains pending.
    pub fn publish_and_replay(&self, entry: &CommandEntry) -> Result<LogReceipt, HistoryError> {
        self.publish_and_replay_with_prune(entry, None)
    }

    pub(crate) fn publish_and_replay_with_prune(
        &self,
        entry: &CommandEntry,
        retention_days: Option<u32>,
    ) -> Result<LogReceipt, HistoryError> {
        let event_id = self.publish(entry)?;
        let report = match self.drain_inner(
            HOOK_REPLAY_LIMIT,
            ReplayFailpoint::None,
            retention_days,
        ) {
            Ok(report) => report,
            Err(error) => {
                tracing::warn!(error = %error, "History event is durable but replay is pending");
                DrainReport {
                    pending: self.pending_count().unwrap_or(1),
                    ..DrainReport::default()
                }
            }
        };
        let materialized = !self.pending_event_exists(&event_id);
        Ok(LogReceipt {
            event_id,
            materialized,
            pending: report.pending,
        })
    }

    /// Replay every currently published event. Only one process can consume a
    /// spool at a time; a contended lock is a normal, non-error result.
    pub fn drain_all(&self) -> Result<DrainReport, HistoryError> {
        self.drain_inner(usize::MAX, ReplayFailpoint::None, None)
    }

    /// Replay every published event while waiting for the replay lock, then
    /// return with that lock still held. Callers can safely open SQLite and
    /// perform an administrative read or write without racing a replayer.
    pub fn drain_all_and_acquire_guard(
        &self,
    ) -> Result<(DrainReport, HistoryReplayGuard), HistoryError> {
        self.ensure_layout()?;
        let lock = open_private_lock_file(&self.lock_path)?;
        FileExt::lock_exclusive(&lock)?;
        let report = self.drain_locked(usize::MAX, ReplayFailpoint::None, None)?;
        Ok((report, HistoryReplayGuard { _lock: lock }))
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn pending_count(&self) -> Result<usize, HistoryError> {
        if !self.pending.exists() {
            return Ok(0);
        }
        let mut count = 0;
        for entry in fs::read_dir(&self.pending)? {
            let path = entry?.path();
            if is_replay_candidate(&path) || has_extension(&path, "tmp") {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn quarantine_count(&self) -> Result<usize, HistoryError> {
        if !self.quarantine.exists() {
            return Ok(0);
        }
        let mut count = 0;
        for entry in fs::read_dir(&self.quarantine)? {
            if has_extension(&entry?.path(), "bad") {
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn acquire_replay_guard(&self) -> Result<HistoryReplayGuard, HistoryError> {
        self.ensure_layout()?;
        let lock = open_private_lock_file(&self.lock_path)?;
        FileExt::lock_exclusive(&lock)?;
        Ok(HistoryReplayGuard { _lock: lock })
    }

    fn drain_inner(
        &self,
        limit: usize,
        failpoint: ReplayFailpoint,
        retention_days: Option<u32>,
    ) -> Result<DrainReport, HistoryError> {
        self.ensure_layout()?;
        let lock = open_private_lock_file(&self.lock_path)?;
        if let Err(error) = FileExt::try_lock_exclusive(&lock) {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(DrainReport {
                    lock_busy: true,
                    pending: self.pending_count()?,
                    ..DrainReport::default()
                });
            }
            return Err(error.into());
        }

        self.drain_locked(limit, failpoint, retention_days)
    }

    fn drain_locked(
        &self,
        limit: usize,
        failpoint: ReplayFailpoint,
        retention_days: Option<u32>,
    ) -> Result<DrainReport, HistoryError> {
        let publish_lock = open_private_lock_file(&self.publish_lock_path)?;
        FileExt::lock_exclusive(&publish_lock)?;
        let mut report = DrainReport::default();
        self.recover_temporary_files(&mut report)?;
        drop(publish_lock);

        let mut candidates = self.replay_candidates()?;
        candidates.truncate(limit);
        if candidates.is_empty() {
            report.pending = self.pending_count()?;
            return Ok(report);
        }

        let db = HistoryDb::open_replay_locked(self.db_path.clone())?;
        let mut changed_pending = false;
        let mut constraint_deferred = Vec::new();
        for original_path in candidates {
            let processing_path = if has_extension(&original_path, "processing") {
                original_path.clone()
            } else {
                let event_prefix = filename_event_prefix(&original_path).unwrap_or("unknown");
                let nonce = hex_bytes(&rand::random::<[u8; 8]>());
                let path = self
                    .pending
                    .join(format!("{event_prefix}-{nonce}.processing"));
                move_atomic(&original_path, &path)?;
                changed_pending = true;
                path
            };

            let event = match decode_event(&processing_path) {
                Ok(event) => event,
                Err(DecodeError::FutureVersion) => {
                    self.restore_pending(&processing_path, &original_path)?;
                    report.deferred += 1;
                    continue;
                }
                Err(DecodeError::Invalid(reason)) => {
                    self.quarantine(&processing_path, reason)?;
                    report.quarantined += 1;
                    changed_pending = true;
                    continue;
                }
            };

            match materialize_event(&db, event)? {
                MaterializeOutcome::Materialized => {
                    finish_materialized_event(&processing_path, failpoint)?;
                    report.materialized += 1;
                    changed_pending = true;
                }
                MaterializeOutcome::DigestMismatch => {
                    self.quarantine(&processing_path, "event-id-digest-mismatch")?;
                    report.quarantined += 1;
                    changed_pending = true;
                }
                MaterializeOutcome::Constraint(event) => {
                    constraint_deferred.push((processing_path, event));
                }
            }
        }

        // A child event can sort before its parent. Retry constraints after
        // every other candidate had a chance to materialize, then quarantine
        // only the fixed point that remains permanently invalid. This prevents
        // one semantic poison event from blocking the whole spool.
        while !constraint_deferred.is_empty() {
            let mut remaining = Vec::new();
            let mut made_progress = false;
            for (processing_path, event) in constraint_deferred {
                match materialize_event(&db, *event)? {
                    MaterializeOutcome::Materialized => {
                        finish_materialized_event(&processing_path, failpoint)?;
                        report.materialized += 1;
                        changed_pending = true;
                        made_progress = true;
                    }
                    MaterializeOutcome::DigestMismatch => {
                        self.quarantine(&processing_path, "event-id-digest-mismatch")?;
                        report.quarantined += 1;
                        changed_pending = true;
                    }
                    MaterializeOutcome::Constraint(event) => {
                        remaining.push((processing_path, event));
                    }
                }
            }
            if remaining.is_empty() {
                break;
            }
            if !made_progress {
                if limit == usize::MAX {
                    for (processing_path, _) in remaining {
                        self.quarantine(&processing_path, "sqlite-constraint")?;
                        report.quarantined += 1;
                        changed_pending = true;
                    }
                } else {
                    // A bounded hook pass may not include the parent that
                    // satisfies this event. Preserve constraints for a later
                    // pass; only an exhaustive replay may classify the fixed
                    // point as permanently invalid.
                    for (processing_path, event) in remaining {
                        let ready_path = self
                            .pending
                            .join(format!("{}.ready", hex_bytes(&event.event_id)));
                        self.restore_pending(&processing_path, &ready_path)?;
                        changed_pending = true;
                    }
                }
                break;
            }
            constraint_deferred = remaining;
        }

        if let Some(retention_days) = retention_days {
            if db.should_auto_prune()? {
                db.prune_older_than_days(u64::from(retention_days), false)?;
                db.record_prune_timestamp()?;
            }
        }

        if changed_pending {
            sync_directory(&self.pending)?;
        }
        report.pending = self.pending_count()?;
        Ok(report)
    }

    fn ensure_layout(&self) -> Result<(), HistoryError> {
        ensure_private_dir(&self.root)?;
        ensure_private_dir(&self.pending)?;
        ensure_private_dir(&self.quarantine)?;
        Ok(())
    }

    fn replay_candidates(&self) -> Result<Vec<PathBuf>, HistoryError> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.pending)? {
            let path = entry?.path();
            if is_replay_candidate(&path) {
                paths.push(path);
            }
        }
        paths.sort();
        Ok(paths)
    }

    fn recover_temporary_files(&self, report: &mut DrainReport) -> Result<(), HistoryError> {
        let mut temp_paths = Vec::new();
        let mut changed_pending = false;
        for entry in fs::read_dir(&self.pending)? {
            let path = entry?.path();
            if has_extension(&path, "tmp") {
                temp_paths.push(path);
            }
        }
        temp_paths.sort();
        for path in temp_paths {
            let event = match decode_event(&path) {
                Ok(event) => event,
                Err(DecodeError::FutureVersion) => {
                    report.deferred += 1;
                    continue;
                }
                Err(DecodeError::Invalid(reason)) => {
                    tracing::debug!(path = %path.display(), reason, "Discarding incomplete unpublished history temp file");
                    fs::remove_file(&path)?;
                    report.discarded_temporary += 1;
                    changed_pending = true;
                    continue;
                }
            };
            let event_hex = hex_bytes(&event.event_id);
            let ready = self.pending.join(format!("{event_hex}.ready"));
            if ready.exists() {
                match decode_event(&ready) {
                    Ok(existing) if existing.digest == event.digest => {
                        fs::remove_file(&path)?;
                    }
                    _ => {
                        self.quarantine(&path, "event-id-collision")?;
                        report.quarantined += 1;
                    }
                }
            } else {
                move_atomic(&path, &ready)?;
            }
            changed_pending = true;
        }
        if changed_pending {
            sync_directory(&self.pending)?;
        }
        Ok(())
    }

    fn pending_event_exists(&self, event_id: &str) -> bool {
        fs::read_dir(&self.pending).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(event_id))
                    && is_replay_candidate(&entry.path())
            })
        })
    }

    fn restore_pending(&self, processing: &Path, original: &Path) -> Result<(), HistoryError> {
        if processing == original {
            return Ok(());
        }
        move_atomic(processing, original)?;
        Ok(())
    }

    fn quarantine(&self, path: &Path, reason: &'static str) -> Result<(), HistoryError> {
        let prefix = filename_event_prefix(path).unwrap_or("unknown");
        let nonce = hex_bytes(&rand::random::<[u8; 8]>());
        let quarantined = self
            .quarantine
            .join(format!("{prefix}-{nonce}.{reason}.bad"));
        move_atomic(path, &quarantined)?;

        let reason_path = quarantined.with_extension("reason");
        let mut reason_file = create_new_private_file(&reason_path)?;
        reason_file.write_all(reason.as_bytes())?;
        reason_file.write_all(b"\n")?;
        reason_file.sync_all()?;
        sync_directory(&self.quarantine)?;
        Ok(())
    }

    #[cfg(test)]
    fn drain_after_commit_failpoint(&self) -> Result<DrainReport, HistoryError> {
        self.drain_inner(usize::MAX, ReplayFailpoint::AfterCommitBeforeUnlink, None)
    }
}

fn decode_event(path: &Path) -> Result<SpoolEvent, DecodeError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| DecodeError::Invalid("metadata"))?;
    if !metadata.file_type().is_file() {
        return Err(DecodeError::Invalid("not-regular-file"));
    }

    let mut file = open_no_follow(path).map_err(|_| DecodeError::Invalid("open"))?;
    let mut prefix = [0_u8; 10];
    file.read_exact(&mut prefix)
        .map_err(|_| DecodeError::Invalid("truncated"))?;
    if &prefix[..8] != MAGIC {
        return Err(DecodeError::Invalid("bad-magic"));
    }
    let version = u16::from_le_bytes([prefix[8], prefix[9]]);
    if version > FORMAT_VERSION {
        return Err(DecodeError::FutureVersion);
    }
    if version != FORMAT_VERSION {
        return Err(DecodeError::Invalid("unsupported-old-version"));
    }

    // Size and layout are version-specific. Inspect only the stable prefix
    // before deferring a future format, so a larger future envelope can never
    // be mistaken for a corrupt v1 event and quarantined.
    let max_file_len = HEADER_LEN.saturating_add(MAX_PAYLOAD_LEN);
    if usize::try_from(metadata.len()).unwrap_or(usize::MAX) > max_file_len {
        return Err(DecodeError::Invalid("oversized"));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(10));
    bytes.extend_from_slice(&prefix);
    file.read_to_end(&mut bytes)
        .map_err(|_| DecodeError::Invalid("read"))?;
    if bytes.len() < HEADER_LEN {
        return Err(DecodeError::Invalid("truncated"));
    }
    if bytes.len() > max_file_len {
        return Err(DecodeError::Invalid("oversized"));
    }

    let event_id: [u8; 16] = bytes[10..26]
        .try_into()
        .map_err(|_| DecodeError::Invalid("event-id"))?;
    let payload_len = u32::from_le_bytes(
        bytes[26..30]
            .try_into()
            .map_err(|_| DecodeError::Invalid("payload-length"))?,
    ) as usize;
    if payload_len > MAX_PAYLOAD_LEN || bytes.len() != HEADER_LEN + payload_len {
        return Err(DecodeError::Invalid("payload-length"));
    }
    let digest: [u8; 32] = bytes[30..62]
        .try_into()
        .map_err(|_| DecodeError::Invalid("digest"))?;
    let payload = &bytes[HEADER_LEN..];
    let actual_digest: [u8; 32] = Sha256::digest(payload).into();
    if actual_digest != digest {
        return Err(DecodeError::Invalid("digest-mismatch"));
    }
    let expected_prefix = hex_bytes(&event_id);
    if filename_event_prefix(path) != Some(expected_prefix.as_str()) {
        return Err(DecodeError::Invalid("filename-id-mismatch"));
    }
    let entry =
        serde_json::from_slice(payload).map_err(|_| DecodeError::Invalid("invalid-json"))?;
    Ok(SpoolEvent {
        event_id,
        digest,
        entry,
    })
}

fn materialize_event(
    db: &HistoryDb,
    event: SpoolEvent,
) -> Result<MaterializeOutcome, HistoryError> {
    let result = db.log_spooled_event(&event.event_id, &event.digest, &event.entry);
    match result {
        Ok(_) => Ok(MaterializeOutcome::Materialized),
        Err(HistoryError::EventDigestMismatch(_)) => Ok(MaterializeOutcome::DigestMismatch),
        Err(error) if is_sqlite_constraint(&error) => {
            Ok(MaterializeOutcome::Constraint(Box::new(event)))
        }
        Err(error) => Err(error),
    }
}

fn is_sqlite_constraint(error: &HistoryError) -> bool {
    matches!(
        error,
        HistoryError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if code.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

fn finish_materialized_event(
    processing_path: &Path,
    failpoint: ReplayFailpoint,
) -> Result<(), HistoryError> {
    if failpoint_after_commit(failpoint) {
        return Err(HistoryError::Io(std::io::Error::other(
            "injected failure after commit before spool unlink",
        )));
    }
    fs::remove_file(processing_path)?;
    Ok(())
}

fn is_replay_candidate(path: &Path) -> bool {
    has_extension(path, "ready") || has_extension(path, "processing")
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension() == Some(OsStr::new(extension))
}

fn filename_event_prefix(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let prefix = name.get(..32)?;
    prefix
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit())
        .then_some(prefix)
}

fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn invalid_data(error: impl std::error::Error + Send + Sync + 'static) -> HistoryError {
    HistoryError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn create_new_private_file(path: &Path) -> Result<File, HistoryError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn open_private_lock_file(path: &Path) -> Result<File, HistoryError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(HistoryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "history lock path is not a regular file: {}",
                path.display()
            ),
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

fn ensure_private_dir(path: &Path) -> Result<(), HistoryError> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            ensure_private_dir_tree_component(parent)?;
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    sync_directory(parent)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(HistoryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "history spool path is not a private directory: {}",
                path.display()
            ),
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_private_dir_tree_component(path: &Path) -> Result<(), HistoryError> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => return Ok(()),
        Ok(_) => {
            return Err(HistoryError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("history parent path is not a directory: {}", path.display()),
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir_tree_component(parent)?;
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                sync_directory(parent)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<(), HistoryError> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<(), HistoryError> {
    Ok(())
}

fn failpoint_after_commit(failpoint: ReplayFailpoint) -> bool {
    #[cfg(test)]
    if failpoint == ReplayFailpoint::AfterCommitBeforeUnlink {
        return true;
    }
    let _ = failpoint;
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HistoryConfig, HistoryRedactionMode};
    use crate::history::HistoryWriter;
    use crate::history::Outcome;
    use std::sync::{Arc, Barrier};
    use tempfile::TempDir;

    fn entry(command: &str) -> CommandEntry {
        CommandEntry {
            command: command.to_owned(),
            outcome: Outcome::Deny,
            ..CommandEntry::default()
        }
    }

    #[test]
    fn publish_and_replay_round_trips_one_event() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());

        let event_id = spool.publish(&entry("[REDACTED]")).unwrap();
        assert_eq!(event_id.len(), 32);
        assert_eq!(spool.pending_count().unwrap(), 1);

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 1);
        assert_eq!(report.pending, 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        let health = db.check_health().unwrap();
        assert_eq!(health.commands_count, 1);
        assert_eq!(health.fts_count, 1);
        assert!(health.integrity_ok);
        assert_eq!(health.foreign_key_violations, 0);
    }

    #[test]
    fn replay_after_commit_before_unlink_is_exactly_once() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        spool.publish(&entry("git reset --hard")).unwrap();

        let error = spool.drain_after_commit_failpoint().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("after commit before spool unlink")
        );
        assert_eq!(
            HistoryDb::open(Some(db_path.clone()))
                .unwrap()
                .count_commands()
                .unwrap(),
            1
        );
        assert_eq!(spool.pending_count().unwrap(), 1);

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 1);
        assert_eq!(report.pending, 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        assert_eq!(db.count_commands().unwrap(), 1);
        assert!(db.check_health().unwrap().fts_in_sync);
    }

    #[test]
    fn replay_recovers_tmp_and_processing_crash_states() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        spool.publish(&entry("tmp-crash-state")).unwrap();
        spool.publish(&entry("processing-crash-state")).unwrap();

        let ready = spool.replay_candidates().unwrap();
        assert_eq!(ready.len(), 2);
        let first_id = filename_event_prefix(&ready[0]).unwrap();
        let tmp_path = spool.pending.join(format!("{first_id}-crashed.tmp"));
        move_atomic(&ready[0], &tmp_path).unwrap();
        let second_id = filename_event_prefix(&ready[1]).unwrap();
        let processing_path = spool
            .pending
            .join(format!("{second_id}-crashed.processing"));
        move_atomic(&ready[1], &processing_path).unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 2);
        assert_eq!(report.pending, 0);
        assert_eq!(report.quarantined, 0);
        assert_eq!(spool.quarantine_count().unwrap(), 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        assert_eq!(db.count_commands().unwrap(), 2);
        assert!(db.check_health().unwrap().fts_in_sync);
    }

    #[test]
    fn existing_ready_event_wins_over_colliding_tmp() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        let canonical_id = spool.publish(&entry("canonical-ready")).unwrap();
        let collision_id = spool.publish(&entry("colliding-temp")).unwrap();

        let canonical_path = spool.pending.join(format!("{canonical_id}.ready"));
        let collision_ready = spool.pending.join(format!("{collision_id}.ready"));
        let canonical = decode_event(&canonical_path).unwrap();
        let mut collision_bytes = fs::read(&collision_ready).unwrap();
        collision_bytes[10..26].copy_from_slice(&canonical.event_id);
        fs::remove_file(&collision_ready).unwrap();
        let event_hex = hex_bytes(&canonical.event_id);
        let collision_path = spool.pending.join(format!("{event_hex}-collision.tmp"));
        let mut collision_file = create_new_private_file(&collision_path).unwrap();
        collision_file.write_all(&collision_bytes).unwrap();
        collision_file.sync_all().unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 1);
        assert_eq!(report.quarantined, 1);
        assert_eq!(report.pending, 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        let entries = db
            .query_commands_for_export(&crate::history::ExportOptions::default())
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "canonical-ready");
    }

    #[test]
    fn writer_redacts_before_durable_publish() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        spool.ensure_layout().unwrap();
        let lock = open_private_lock_file(&spool.lock_path).unwrap();
        FileExt::lock_exclusive(&lock).unwrap();

        let writer = HistoryWriter::new(
            Some(db_path),
            &HistoryConfig {
                enabled: true,
                redaction_mode: HistoryRedactionMode::Full,
                ..HistoryConfig::default()
            },
        );
        let receipt = writer.log(entry("token=raw-secret-value")).unwrap();
        assert!(!receipt.materialized);
        let ready = spool.replay_candidates().unwrap();
        assert_eq!(ready.len(), 1);
        let bytes = fs::read(&ready[0]).unwrap();
        assert!(
            !bytes
                .windows(b"raw-secret-value".len())
                .any(|window| window == b"raw-secret-value")
        );
        assert!(
            bytes
                .windows(b"[REDACTED]".len())
                .any(|window| window == b"[REDACTED]")
        );
        FileExt::unlock(&lock).unwrap();
        spool.drain_all().unwrap();
    }

    #[test]
    fn parallel_publishers_materialize_exactly_once() {
        const WRITERS: usize = 32;
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let barrier = Arc::new(Barrier::new(WRITERS));

        std::thread::scope(|scope| {
            for index in 0..WRITERS {
                let barrier = Arc::clone(&barrier);
                let db_path = db_path.clone();
                scope.spawn(move || {
                    let spool = HistorySpool::for_db(db_path);
                    barrier.wait();
                    spool
                        .publish_and_replay(&entry(&format!("probe-{index}")))
                        .unwrap();
                });
            }
        });

        let spool = HistorySpool::for_db(db_path.clone());
        let report = spool.drain_all().unwrap();
        assert_eq!(report.pending, 0);
        assert_eq!(spool.quarantine_count().unwrap(), 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        assert_eq!(db.count_commands().unwrap(), WRITERS as u64);
        let health = db.check_health().unwrap();
        assert!(health.integrity_ok);
        assert!(health.fts_in_sync);
    }

    #[test]
    fn corrupt_event_is_quarantined_without_blocking_later_events() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        spool.ensure_layout().unwrap();
        let corrupt = spool.pending.join("00000000000000000000000000000000.ready");
        let mut file = create_new_private_file(&corrupt).unwrap();
        file.write_all(b"truncated").unwrap();
        file.sync_all().unwrap();
        spool.publish(&entry("valid-after-corruption")).unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 1);
        assert_eq!(report.quarantined, 1);
        assert_eq!(report.pending, 0);
        assert_eq!(spool.quarantine_count().unwrap(), 1);
        assert_eq!(
            HistoryDb::open(Some(db_path))
                .unwrap()
                .count_commands()
                .unwrap(),
            1
        );
    }

    #[test]
    fn incomplete_unpublished_tmp_is_discarded_without_quarantine() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path);
        spool.ensure_layout().unwrap();
        let tmp = spool
            .pending
            .join("00000000000000000000000000000000-crashed.tmp");
        let mut file = create_new_private_file(&tmp).unwrap();
        file.write_all(b"partial").unwrap();
        file.sync_all().unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.discarded_temporary, 1);
        assert_eq!(report.quarantined, 0);
        assert_eq!(report.pending, 0);
        assert_eq!(spool.quarantine_count().unwrap(), 0);
    }

    #[test]
    fn larger_future_format_is_deferred_without_reading_or_quarantine() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path);
        spool.ensure_layout().unwrap();
        let ready = spool.pending.join("00000000000000000000000000000000.ready");
        let mut file = create_new_private_file(&ready).unwrap();
        file.write_all(MAGIC).unwrap();
        file.write_all(&(FORMAT_VERSION + 1).to_le_bytes()).unwrap();
        file.set_len((HEADER_LEN + MAX_PAYLOAD_LEN + 1) as u64)
            .unwrap();
        file.sync_all().unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.deferred, 1);
        assert_eq!(report.quarantined, 0);
        assert_eq!(report.pending, 1);
        assert!(ready.exists());
        assert_eq!(spool.quarantine_count().unwrap(), 0);
    }

    #[test]
    fn permanent_constraint_event_is_quarantined_without_blocking_later_events() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        let mut poison = entry("missing-parent");
        poison.parent_command_id = Some(999);
        spool.publish(&poison).unwrap();
        spool.publish(&entry("valid-after-poison")).unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 1);
        assert_eq!(report.quarantined, 1);
        assert_eq!(report.pending, 0);
        assert_eq!(spool.quarantine_count().unwrap(), 1);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        let commands = db
            .query_commands_for_export(&crate::history::ExportOptions::default())
            .unwrap();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command, "valid-after-poison");
    }

    #[test]
    fn bounded_hook_pass_preserves_unresolved_constraint_for_exhaustive_replay() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path);
        let mut unresolved = entry("parent-may-be-outside-window");
        unresolved.parent_command_id = Some(999);
        spool.publish(&unresolved).unwrap();

        let bounded = spool
            .drain_inner(HOOK_REPLAY_LIMIT, ReplayFailpoint::None, None)
            .unwrap();
        assert_eq!(bounded.quarantined, 0);
        assert_eq!(bounded.pending, 1);
        assert_eq!(spool.quarantine_count().unwrap(), 0);

        let exhaustive = spool.drain_all().unwrap();
        assert_eq!(exhaustive.quarantined, 1);
        assert_eq!(exhaustive.pending, 0);
    }

    #[test]
    fn constraint_event_is_retried_after_its_parent_materializes() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("history.db");
        let spool = HistorySpool::for_db(db_path.clone());
        let mut child = entry("child");
        child.parent_command_id = Some(1);
        spool.publish(&child).unwrap();
        spool.publish(&entry("parent")).unwrap();

        let report = spool.drain_all().unwrap();
        assert_eq!(report.materialized, 2);
        assert_eq!(report.quarantined, 0);
        assert_eq!(report.pending, 0);
        let db = HistoryDb::open(Some(db_path)).unwrap();
        assert_eq!(db.count_commands().unwrap(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn replay_lock_refuses_a_final_component_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let spool = HistorySpool::for_db(temp.path().join("history.db"));
        spool.ensure_layout().unwrap();
        let target = temp.path().join("unrelated-file");
        create_new_private_file(&target).unwrap();
        symlink(&target, &spool.lock_path).unwrap();

        assert!(spool.acquire_replay_guard().is_err());
    }
}

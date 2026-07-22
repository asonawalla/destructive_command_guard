//! Synchronous durable history producer facade.

use super::{HistoryDb, HistorySpool, LogReceipt};
use crate::config::{HistoryConfig, HistoryRedactionMode};
use crate::logging::{RedactionConfig, RedactionMode};
use std::path::PathBuf;
use tracing::warn;

#[derive(Clone)]
pub struct HistoryFlushHandle {
    spool: HistorySpool,
}

impl HistoryFlushHandle {
    /// Replay all currently pending events. Durable events remain in the spool
    /// if another process owns replay or SQLite cannot be opened.
    pub fn flush_sync(&self) {
        if let Err(error) = self.spool.drain_all() {
            warn!(error = %error, "History replay remains pending");
        }
    }
}

/// History writer that durably publishes before it attempts SQLite I/O.
pub struct HistoryWriter {
    spool: Option<HistorySpool>,
    redaction_mode: HistoryRedactionMode,
    session_id: String,
    auto_prune: bool,
    retention_days: u32,
}

impl HistoryWriter {
    #[must_use]
    pub fn new(db_path: Option<PathBuf>, config: &HistoryConfig) -> Self {
        if !config.enabled {
            return Self::disabled();
        }
        let db_path = db_path.unwrap_or_else(HistoryDb::default_path);
        Self {
            spool: Some(HistorySpool::for_db(db_path)),
            redaction_mode: config.redaction_mode,
            session_id: generate_session_id(),
            auto_prune: config.auto_prune,
            retention_days: config.retention_days,
        }
    }

    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            spool: None,
            redaction_mode: HistoryRedactionMode::Pattern,
            session_id: String::new(),
            auto_prune: false,
            retention_days: 0,
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn flush_handle(&self) -> Option<HistoryFlushHandle> {
        self.spool.clone().map(|spool| HistoryFlushHandle { spool })
    }

    /// Durably publish an event, then opportunistically materialize it.
    ///
    /// An error means the event was not durably accepted. If SQLite is busy or
    /// unavailable after publication, this returns a successful pending
    /// receipt and a later process can replay the event.
    pub fn log(&self, mut entry: super::CommandEntry) -> Result<LogReceipt, super::HistoryError> {
        let Some(spool) = &self.spool else {
            return Ok(LogReceipt {
                event_id: String::new(),
                materialized: false,
                pending: 0,
            });
        };

        entry.command = redact_for_history(&entry.command, self.redaction_mode);
        if entry.session_id.is_none() && !self.session_id.is_empty() {
            entry.session_id = Some(self.session_id.clone());
        }
        let retention_days = self.auto_prune.then_some(self.retention_days);
        spool.publish_and_replay_with_prune(&entry, retention_days)
    }

    pub fn flush(&self) {
        self.flush_sync();
    }

    pub fn flush_sync(&self) {
        if let Some(handle) = self.flush_handle() {
            handle.flush_sync();
        }
    }

    /// Retained as a source-compatible no-op. There is no in-memory worker to
    /// detach; dropping a writer performs no storage I/O.
    pub fn detach_worker_on_drop(&mut self) {}
}

fn generate_session_id() -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or(0)
            .to_le_bytes(),
    );
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(format!("{:?}", std::thread::current().id()).as_bytes());
    let digest = hasher.finalize();
    format!(
        "ses-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
    )
}

fn redact_for_history(command: &str, mode: HistoryRedactionMode) -> String {
    match mode {
        HistoryRedactionMode::None => command.to_owned(),
        HistoryRedactionMode::Full => "[REDACTED]".to_owned(),
        HistoryRedactionMode::Pattern => {
            let config = RedactionConfig {
                enabled: true,
                mode: RedactionMode::Arguments,
                ..RedactionConfig::default()
            };
            crate::logging::redact_command(command, &config)
        }
    }
}

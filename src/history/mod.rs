//! Command history database for DCG.
//!
//! This module provides SQLite-based history collection and querying for
//! tracking all commands evaluated by DCG across agent sessions.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────┐
//! │                      HistoryDb                                   │
//! │  (SQLite database for command history and analytics)            │
//! └─────────────────────────────────────────────────────────────────┘
//!                                  │
//!           ┌──────────────────────┼──────────────────────┐
//!           ▼                      ▼                      ▼
//! ┌─────────────────┐    ┌─────────────────┐    ┌─────────────────┐
//! │  commands table │    │  commands_fts   │    │ schema_version  │
//! │  (main storage) │    │  (full-text)    │    │  (migrations)   │
//! └─────────────────┘    └─────────────────┘    └─────────────────┘
//! ```
//!
//! # Usage
//!
//! ```ignore
//! use destructive_command_guard::config::HistoryConfig;
//! use destructive_command_guard::history::{CommandEntry, HistoryWriter, Outcome};
//!
//! let config = HistoryConfig {
//!     enabled: true,
//!     ..HistoryConfig::default()
//! };
//! let writer = HistoryWriter::new(None, &config);
//! writer.log(CommandEntry {
//!     timestamp: chrono::Utc::now(),
//!     agent_type: "claude_code".into(),
//!     working_dir: "/path/to/project".into(),
//!     command: "git status".into(),
//!     outcome: Outcome::Allow,
//!     ..Default::default()
//! })?;
//! ```

mod schema;
mod spool;
mod sqlite;
mod writer;

pub use schema::{
    AgentStat, BackupResult, CURRENT_SCHEMA_VERSION, CheckResult, CommandEntry,
    DEFAULT_DB_FILENAME, ExportFilters, ExportOptions, ExportedData, FrequentBlock,
    HistoryAnalyzer, HistoryDb, HistoryError, HistoryStats, InteractiveAllowlistAuditEntry,
    InteractiveAllowlistOptionType, Outcome, OutcomeStats, PackEffectivenessAnalysis,
    PackRecommendation, PathCluster, PatternEffectiveness, PatternStat, PerformanceStats,
    PotentialGap, ProjectStat, RecommendationType, RuleMetrics, RuleTrend, StatsTrends,
    SuggestionAction, SuggestionAuditEntry, SuggestionCandidate,
};
pub use spool::{DrainReport, HistoryReplayGuard, HistorySpool, LogReceipt};
pub use sqlite::{Connection as HistoryConnection, SqliteValue};
pub use writer::{HistoryFlushHandle, HistoryWriter};

/// Environment variable to override the history database path.
pub const ENV_HISTORY_DB_PATH: &str = "DCG_HISTORY_DB";

/// Environment variable to disable history collection entirely.
pub const ENV_HISTORY_DISABLED: &str = "DCG_HISTORY_DISABLED";

/// Resolve the history database override consistently for hook and CLI paths.
/// The explicit environment variable takes precedence over configuration.
#[must_use]
pub fn resolve_database_path(config: &crate::config::HistoryConfig) -> Option<std::path::PathBuf> {
    resolve_database_path_from(config, std::env::var_os(ENV_HISTORY_DB_PATH))
}

fn resolve_database_path_from(
    config: &crate::config::HistoryConfig,
    environment_path: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    environment_path
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| config.expanded_database_path())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_database_path_precedes_configured_path() {
        let config = crate::config::HistoryConfig {
            database_path: Some("/configured/history.db".to_string()),
            ..crate::config::HistoryConfig::default()
        };
        assert_eq!(
            resolve_database_path_from(&config, Some("/environment/history.db".into())),
            Some(std::path::PathBuf::from("/environment/history.db"))
        );
    }
}

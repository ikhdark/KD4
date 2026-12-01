//! SQLite-backed state for rollout metadata.
//!
//! This crate owns the SQLite schema, migrations, and runtime APIs. The
//! rollout-specific initialization, backfill orchestration, reconciliation,
//! and filesystem fallback bridge lives in `codex-rollout::state_integration`
//! so this crate does not depend on the rollout representation.

const _: () = assert!(
    libsqlite3_sys::SQLITE_VERSION_NUMBER >= 3_051_003,
    "bundled SQLite must include the WAL-reset corruption fix",
);

mod audit;
mod bugs;
mod extract;
pub mod log_db;
mod migrations;
mod model;
mod runtime;
mod telemetry;

pub use model::CreatedProject;
pub use model::LogEntry;
pub use model::LogQuery;
pub use model::LogRow;
pub use model::Project;
pub use model::ProjectRoot;
pub use model::ProjectSortKey;
pub use model::ProjectsPage;
/// Preferred entrypoint: owns configuration and metrics.
pub use runtime::StateRuntime;
pub use runtime::InputReceipt;
pub use runtime::{ExternalAgentConfigImportFailureRecord, ExternalAgentConfigImportHistoryCursor, ExternalAgentConfigImportHistoryRecord, ExternalAgentConfigImportSuccessRecord};
pub use runtime::connect_sqlite_pool_with_retry;

pub use audit::ThreadStateAuditRow;
pub use audit::read_thread_state_audit_rows;
pub use bugs::BugAttemptReceipt;
pub use bugs::BugClaim;
pub use bugs::BugClassification;
pub use bugs::BugCreateParams;
pub use bugs::BugCreateResult;
pub use bugs::BugFailureCategory;
pub use bugs::BugStore;
pub use extract::ThreadMetadataRolloutReducer;
/// Low-level storage engine: useful for focused tests.
///
/// Most consumers should prefer [`StateRuntime`].
pub use extract::apply_rollout_item;
pub use extract::apply_rollout_items;
pub use extract::latest_rollout_recency_at;
pub use extract::rollout_item_affects_thread_metadata;
pub use migrations::migrate_tolerating_concurrent_initializers;
pub use model::AgentJob;
pub use model::AgentJobCreateParams;
pub use model::AgentJobItem;
pub use model::AgentJobItemCreateParams;
pub use model::AgentJobItemStatus;
pub use model::AgentJobProgress;
pub use model::AgentJobStatus;
pub use model::Anchor;
pub use model::BackfillState;
pub use model::BackfillClaim;
pub use model::BackfillStats;
pub use model::BackfillStatus;
pub use model::DirectionalThreadSpawnEdgeStatus;
pub use model::ExtractionOutcome;
pub use model::SortDirection;
pub use model::SortKey;
pub use model::ThreadMetadata;
pub use model::ThreadMetadataBuilder;
pub use model::ThreadRelationFilter;
pub use model::ThreadsPage;
pub use runtime::ExplicitThreadGitFields;
pub use runtime::LogReader;
pub use runtime::RemoteControlEnrollmentRecord;
pub use runtime::RuntimeDbBackup;
pub use runtime::RuntimeDbPath;
pub use runtime::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
pub use runtime::ThreadFilterOptions;
pub use runtime::ThreadGitCompatibilityIntent;
pub use runtime::ThreadGitCompatibilityPrepare;
pub use runtime::ThreadGitCompatibilityRecord;
pub use runtime::ThreadMetadataPatchCommit;
pub use runtime::ThreadSpawnEdgeWriteError;
pub use runtime::backup_runtime_db_for_fresh_start;
pub use runtime::is_sqlite_corruption_error;
pub use runtime::logs_db_filename;
pub use runtime::logs_db_path;
pub use runtime::runtime_db_path_for_corruption_error;
pub use runtime::runtime_db_paths;
pub use runtime::sqlite_error_detail_is_corruption;
pub use runtime::sqlite_error_detail_is_lock;
pub use runtime::sqlite_integrity_check;
pub use runtime::state_db_filename;
pub use runtime::state_db_path;
pub use telemetry::DbTelemetry;
pub use telemetry::DbTelemetryHandle;
pub use telemetry::install_process_db_telemetry;
pub use telemetry::record_fallback;

/// Environment variable for overriding the SQLite state database home directory.
pub const SQLITE_HOME_ENV: &str = "CODEX_SQLITE_HOME";

pub const LOGS_DB_FILENAME: &str = "logs_2.sqlite";
pub const BUGS_DB_FILENAME: &str = "bugs_1.sqlite";
pub const STATE_DB_FILENAME: &str = "state_5.sqlite";

/// Errors encountered during DB operations. Tags: [stage]
pub const DB_ERROR_METRIC: &str = "codex.db.error";
/// Metrics on backfill process. Tags: [status]
pub const DB_METRIC_BACKFILL: &str = "codex.db.backfill";
/// Metrics on backfill duration. Tags: [status]
pub const DB_METRIC_BACKFILL_DURATION_MS: &str = "codex.db.backfill.duration_ms";
/// SQLite initialization attempts. Tags: [status, phase, db, error]
pub const DB_INIT_METRIC: &str = "codex.sqlite.init.count";
/// SQLite initialization latency. Tags: [status, phase, db, error]
pub const DB_INIT_DURATION_METRIC: &str = "codex.sqlite.init.duration_ms";
/// State-log insertion and retention phase latency. Tags: [operation, phase, status, error]
pub const DB_LOG_PHASE_DURATION_METRIC: &str = "codex.sqlite.logs.phase.duration_ms";
/// State-log retention lifecycle events. Tags: [event]
pub const DB_LOG_RETENTION_METRIC: &str = "codex.sqlite.logs.retention.count";
/// Rollout fallback attempts. Tags: [caller, reason]
pub const DB_FALLBACK_METRIC: &str = "codex.sqlite.fallback.count";

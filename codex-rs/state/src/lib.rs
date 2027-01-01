//! SQLite-backed state for rollout metadata.
//!
//! This crate owns the SQLite schema, migrations, runtime APIs, and reduction
//! of protocol rollout items into thread metadata. `codex-rollout::state_integration`
//! owns JSONL-specific initialization, backfill orchestration, reconciliation,
//! and filesystem fallback.

const _: () = assert!(
    libsqlite3_sys::SQLITE_VERSION_NUMBER >= 3_051_003,
    "bundled SQLite must include the WAL-reset corruption fix",
);

mod audit;
mod extract;
pub mod log_db;
mod migrations;
mod model;
mod runtime;
mod telemetry;
pub mod thread_metadata_codec;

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
pub use runtime::check_queue_db_authority;
pub use runtime::connect_sqlite_pool_with_retry;

pub use audit::ThreadStateAuditRow;
pub use extract::RolloutProviderAttribution;
pub use extract::ThreadMetadataRolloutReducer;
pub use extract::apply_rollout_items;
pub use extract::latest_rollout_recency_at;
pub use extract::rollout_item_affects_thread_metadata;
pub use extract::user_message_title;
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
pub use model::UnreadableRollout;
pub use runtime::ExplicitThreadGitFields;
pub use runtime::LOG_DB_LABEL;
pub use runtime::LogReader;
pub use runtime::PROJECT_NOT_FOUND;
pub use runtime::QUEUE_DB_LABEL;
pub use runtime::PromptStore;
pub use runtime::QueueDbFault;
pub use runtime::QueueDbUnavailable;
pub use runtime::RemoteControlEnrollmentRecord;
pub use runtime::RuntimeDbBackup;
pub use runtime::RuntimeDbPath;
pub use runtime::STATE_DB_LABEL;
pub use runtime::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
pub use runtime::THREAD_NOT_FOUND;
pub use runtime::ThreadFilterOptions;
pub use runtime::ThreadGitCompatibilityIntent;
pub use runtime::ThreadGitCompatibilityPrepare;
pub use runtime::ThreadGitCompatibilityRecord;
pub use runtime::ThreadMetadataPatchCommit;
pub use runtime::ThreadSpawnEdgeWriteError;
pub use runtime::TurnCommand;
pub use runtime::TurnEdit;
pub use runtime::TurnHistoryEntry;
pub use runtime::TurnHistoryFound;
pub use runtime::TurnHistoryFrontier;
pub use runtime::TurnHistoryHit;
pub use runtime::TurnHistoryPass;
pub use runtime::TurnHistoryQuery;
pub use runtime::TurnHistoryScope;
pub use runtime::TurnHistorySource;
pub use runtime::is_deleted_project_key_error;
pub use runtime::is_project_cursor_error;
pub use runtime::is_project_move_error;
pub use runtime::is_sqlite_corruption_error;
pub use runtime::logs_db_path;
pub use runtime::project_not_found;
pub use runtime::queue_db_fault;
pub use runtime::queue_db_is_required;
pub use runtime::queue_db_path;
pub use runtime::queued_prompts_in_state_db;
pub use runtime::runtime_db_path_for_corruption_error;
pub use runtime::runtime_db_paths;
pub use runtime::sqlite_error_detail_is_corruption;
pub use runtime::sqlite_error_detail_is_lock;
pub use runtime::sqlite_integrity_check;
pub use runtime::state_db_path;
pub use runtime::thread_not_found;
pub use telemetry::DbTelemetry;
pub use telemetry::DbTelemetryHandle;
pub use telemetry::install_process_db_telemetry;
pub use telemetry::record_fallback;

/// Environment variable for overriding the SQLite state database home directory.
pub const SQLITE_HOME_ENV: &str = "CODEX_SQLITE_HOME";

pub const LOGS_DB_FILENAME: &str = "logs_2.sqlite";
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

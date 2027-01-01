//! Rollout persistence and discovery for Codex session files.

use std::sync::LazyLock;

use codex_protocol::protocol::SessionSource;

pub(crate) mod compression;
pub(crate) mod config;
pub(crate) mod list;
pub(crate) mod metadata;
mod payload_artifact;
mod diagnostic_revision;
mod history_gap;
mod persistence_metrics;
pub(crate) mod policy;
pub(crate) mod recorder;
mod retained_request;
pub(crate) mod search;
mod sqlite_metrics;
mod staging;
pub mod state_integration;
mod tool_manifest;
mod turn_history;
mod wire;
mod writer_lock;
pub use compression::open_regular_rollout_identity_file;
pub use compression::restore_staged_rollout_no_replace;
pub use compression::rollout_files_for_deletion;
pub use compression::try_lock_rollout_for_maintenance;
pub use payload_artifact::PayloadDependencyVersion;
pub use payload_artifact::RolloutHistoryVersion;
pub use payload_artifact::hydrate_verification_line;
pub use payload_artifact::KIND as PAYLOAD_REFERENCE_KIND;
pub use payload_artifact::parse_reference as parse_payload_reference;
pub use payload_artifact::payload_dependencies_unchanged;
pub use payload_artifact::payload_versions_match;
pub use payload_artifact::{collect_home_payloads, home_retention_enabled};
pub use recorder::ensure_rollout_source_integrity;
pub use staging::DeleteStageKind;
pub use staging::RECOVERABLE_DELETE_PREFIX;
pub use staging::has_recoverable_delete_staging;
pub use writer_lock::acquire_thread_writer;

pub(crate) use codex_protocol::protocol;

pub const SESSIONS_SUBDIR: &str = "sessions";
pub const ARCHIVED_SESSIONS_SUBDIR: &str = "archived_sessions";
pub static INTERACTIVE_SESSION_SOURCES: LazyLock<Vec<SessionSource>> = LazyLock::new(|| {
    vec![
        SessionSource::Cli,
        SessionSource::VSCode,
        SessionSource::Custom("atlas".to_string()),
        SessionSource::Custom("chatgpt".to_string()),
    ]
});

pub use codex_protocol::protocol::SessionMeta;
pub use compression::RolloutCompressionWorker;
pub use compression::existing_rollout_path;
pub use compression::existing_rollout_path_blocking;
pub use compression::try_existing_rollout_path;
pub use compression::lock_rollout_moves;
pub use compression::move_rollout_to_directory;
pub use compression::move_rollout_to_directory_with_owner;
pub use compression::plain_rollout_path;
pub use compression::spawn_rollout_compression_worker;
pub use compression::try_lock_rollout_moves;
pub use config::RolloutConfig;
pub use config::RolloutConfigView;
pub use list::Cursor;
pub use list::SortDirection;
pub use list::ThreadSortKey;
pub use list::ThreadRolloutInventory;
pub use list::find_archived_thread_path_by_id_str;
pub use list::find_thread_path_by_id_str;
pub use list::find_thread_rollout_paths;
pub use list::parse_cursor;
pub use list::read_session_meta_line;
pub use list::rollout_date_parts;
pub use list::rollout_path_names_thread;
pub use list::verified_rollout_thread_id;
pub use metadata::builder_from_items;
pub use metadata::has_unavailable_session_meta;
pub use metadata::unreadable_rollout;
pub use metadata::unreadable_rollout_of_thread;
pub use metadata::parse_session_timestamp;
pub use persistence_metrics::RolloutPersistenceTelemetry;
pub use persistence_metrics::measure_and_filter_rollout_items;
pub use policy::is_persisted_rollout_item;
pub use policy::persisted_rollout_items;
pub use policy::should_persist_event_msg;
pub use recorder::DiagnosticOriginSource;
pub use recorder::DurableRolloutAppendOutcome;
pub use recorder::RESUME_THREAD_MISMATCH;
pub use recorder::RolloutAppendCheckpoint;
pub use recorder::RolloutBatchAdmission;
pub use recorder::RolloutBatchAdmissionError;
pub use recorder::RolloutMaintenanceGuard;
pub use recorder::RolloutRecorder;
pub use recorder::RolloutRecorderParams;
pub use recorder::append_checkpointed_session_meta;
pub use recorder::current_harness_build_info;
pub use recorder::is_rollout_reconstruction_notice;
pub use recorder::is_rollout_reconstruction_notice_id;
pub use recorder::replay_checkpointed_session_meta;
pub use retained_request::RetainedRequest;
pub use retained_request::last_retained_request;
pub use search::RolloutSearchQuery;
pub use state_integration::StateDbHandle;
pub use state_integration::sqlite_telemetry_recorder;
pub use tool_manifest::ToolManifestDictionary;
pub use turn_history::TurnHistoryCoverage;
pub use turn_history::refresh_turn_history;


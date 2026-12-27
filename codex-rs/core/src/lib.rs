//! Core runtime: threads, sessions, model turns, and tool execution.
//!
//! Follow a request from `thread_manager.rs` through `session/session.rs`
//! and `session/turn.rs`. Use the subsystem entry points below to find the
//! implementation rather than following unrelated crate-level re-exports.
//!
//! | Responsibility | Start here (paths relative to `src/`) |
//! | --- | --- |
//! | Session state and usage | `session.rs`, `session/settings.rs`, `state.rs`, `session/model_usage.rs` |
//! | Session startup and replay capture | `session/session.rs`, `session/rollout_persistence.rs` |
//! | Sampling, retries, and tool results | `session/turn.rs`, `session/turn/sampling_attempt.rs`, `session/turn/` |
//! | Sampling gates and prompt admission | `session/turn/sampling_admission.rs`, `session/turn/prepared_prompt.rs` |
//! | Execution control and stopping decisions | `session/turn_execution.rs`, `session/turn_execution/` |
//! | Provider-native remote compaction | `compact/remote.rs` |
//! | Tool admission, dispatch and cancellation | `tools/parallel.rs`, `tools/parallel/`, `tools/router.rs`, `tools/registry.rs`, `tools/registry/` |
//! | Code Mode and nested results | `tools/code_mode.rs`, `tools/code_mode/nested_dispatch.rs`, `tools/code_mode/nested_results.rs` |
//! | Process lifecycle and command handlers | `unified_exec.rs`, `tools/handlers/unified_exec.rs`, `tools/handlers/unified_exec/` |
//! | Managed patch readback and registered consumers | `tools/source_path_repair.rs`, `tools/source_path_repair/` |
//! | Agent completion delivery | `agent_communication/completion.rs` |
//! | Rollout truncation and user-turn boundaries | `rollout/truncation.rs` |
//!
//! Re-exports can point to sibling crates. For example, the model transport
//! implementation lives in `codex-model-client`, not in this crate.

// The Windows transport future exceeds the default trait-solver recursion depth.
#![recursion_limit = "256"]
// Prevent accidental direct writes to stdout/stderr in library code. All
// user-visible output must go through the appropriate abstraction (e.g.,
// the TUI or the tracing stack).
#![deny(clippy::print_stdout, clippy::print_stderr)]

mod apply_patch;
pub(crate) use codex_model_client::client;
pub(crate) use codex_model_client::client_common;
pub(crate) use codex_model_client::responses_metadata;
mod responses_retry;
pub(crate) mod session;
pub use responses_metadata::CodexResponsesMetadata;
pub use session::SteerInputError;
pub use session::TURN_START_ID_NEEDS_INPUT;
pub use session::TURN_START_ID_REUSED;
pub use session::ThreadSettingsUpdateError;
mod codex_thread;
pub mod compact;
pub(crate) use codex_runtime_config::config_lock;
pub use codex_thread::BackgroundTerminalInfo;
pub use codex_thread::CodexThread;
pub use codex_thread::CodexThreadSettingsOverrides;
pub use codex_thread::ThreadConfigSnapshot;
pub use codex_thread::TurnFinalizationTimeout;
pub use elicitation::OUT_OF_BAND_LEASE_EXISTS;
pub use elicitation::OutOfBandElicitationLeaseId;
pub use session::turn_context::TurnContext;
mod agent;
mod agent_communication;
pub(crate) use codex_model_client::attestation;
mod command_canonicalization;
pub use codex_runtime_config::config;
pub mod context;
mod context_manager;
mod digest_writer;
mod elicitation;
mod environment_selection;
mod file_dependency;
pub mod exec;
pub mod exec_env;
mod exec_policy;
mod git_workspace;
mod hook_runtime;
mod hook_mcp_executor;
pub(crate) use codex_model_client::image_preparation;
mod installation_id;

pub(crate) mod mcp;
mod mcp_tool_exposure;
pub use codex_mcp::SandboxState;
pub use mcp::McpManager;
mod mcp_tool_call;
pub use codex_plugin::mention_syntax::PLUGIN_TEXT_MENTION_SIGIL;
pub use codex_plugin::mention_syntax::TOOL_MENTION_SIGIL;
pub(crate) mod plugins;
mod project_discovery;
#[doc(hidden)]
pub(crate) mod prompt_debug;
#[doc(hidden)]
pub use prompt_debug::build_prompt_input;
mod sandbox_tags;
mod session_startup_prewarm;
mod output_item_completion;
pub use codex_tool_artifacts::RetainedCommandOutputPage;
pub use codex_tool_artifacts::image_generation_artifact_path;
pub use codex_tool_artifacts::read_retained_command_output_page;
pub(crate) use codex_conversation::stable_context;
pub(crate) use codex_turn_timing::startup_timing;
pub use codex_turn_timing::startup_timing::StartupPhaseLog;
mod unified_exec;
pub use client::X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER;
pub use codex_rollout::state_integration::StateDbHandle;
pub(crate) use codex_conversation::event_mapping;
pub mod offline_driver;
mod thread_manager;
pub use thread_manager::ForkSnapshot;
pub use thread_manager::NewThread;
pub use thread_manager::StartThreadOptions;
pub use thread_manager::ThreadCreatedThreadGuard;
pub use thread_manager::ThreadManager;
pub use thread_manager::ThreadSettingsReconstruction;
pub use thread_manager::ThreadShutdownReport;
pub use thread_manager::build_models_manager;
pub use thread_manager::interrupted_fork_history_for_display;
pub use thread_manager::local_thread_store;
pub use thread_manager::missing_persisted_history;
pub(crate) mod agents_md;
mod agents_md_manager;
pub use agents_md::DEFAULT_AGENTS_MD_FILENAME;
pub use agents_md::LOCAL_AGENTS_MD_FILENAME;
pub use agents_md::LoadedAgentsMd;
pub use agents_md::project_doc_candidate_filenames;
mod rollout;
pub(crate) mod safety;
pub mod shell;
pub use rollout::truncation::truncate_rollout_after_turn_id;
mod scoped_workspace_gate;
pub(crate) use codex_conversation::tool_history;
pub(crate) use codex_conversation::tool_occurrence;
mod tools;
pub(crate) mod turn_diff_tracker;
mod turn_metadata;
mod turn_timing;
use codex_command_analysis::validation;
pub use codex_command_analysis::validation::full_dot_five_argv_refusal;
mod validation_resources;
mod validation_task;
mod workspace_operation_gate;
mod bounded_path_list;
pub(crate) use codex_tools::FunctionCallError;

pub async fn init_state_db(config: &config::Config) -> Option<StateDbHandle> {
    codex_rollout::state_integration::init(config).await
}
pub use rollout::ARCHIVED_SESSIONS_SUBDIR;
pub use rollout::Cursor;
pub use rollout::INTERACTIVE_SESSION_SOURCES;
pub use rollout::RolloutRecorder;
pub use rollout::RolloutRecorderParams;
pub use rollout::SESSIONS_SUBDIR;
pub use rollout::SessionMeta;
pub use rollout::SortDirection;
pub use rollout::ThreadSortKey;
pub use rollout::find_archived_thread_path_by_id_str;
pub use rollout::find_thread_path_by_id_str;
pub use rollout::parse_cursor;
pub use rollout::read_session_meta_line;
pub use rollout::rollout_date_parts;
mod invariants;
mod plan_store;
pub mod retry;
mod state;
pub use state::additional_context_rendered_bytes;
mod task_disposition;
mod tasks;
mod user_shell_command;

pub use attestation::AttestationContext;
pub use attestation::AttestationProvider;
pub use attestation::GenerateAttestationFuture;
pub use client::ModelClient;
pub use client::ModelClientSession;
pub use client::validate_request_effort_for_model;
pub use client::X_CODEX_INSTALLATION_ID_HEADER;
pub use client::X_CODEX_ROUTING_HINT_HEADER;
pub use client::X_CODEX_TURN_METADATA_HEADER;
pub use codex_model_client::{ScriptedModel, ScriptedReply, ScriptedReplyFuture, ScriptedRequest};
pub use client_common::Prompt;
pub use client_common::ResponseEvent;
pub use client_common::ResponseStream;
pub use compact::content_items_to_text;
pub use event_mapping::parse_turn_item;
pub use exec_policy::ExecPolicyError;
pub use exec_policy::check_execpolicy_for_warnings;
pub use exec_policy::format_exec_policy_error_with_source;
pub use exec_policy::load_exec_policy;
pub use installation_id::resolve_installation_id;
pub mod otel_init;

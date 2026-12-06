//! Core runtime: threads, sessions, model turns, and tool execution.
//!
//! Follow a request from `thread_manager.rs` through `session/session.rs`
//! and `session/turn.rs`. Use the subsystem entry points below to find the
//! implementation rather than following unrelated crate-level re-exports.
//!
//! | Responsibility | Start here (paths relative to `src/`) |
//! | --- | --- |
//! | Session state and usage | `session/mod.rs`, `state/`, `session/model_usage.rs` |
//! | Sampling, retries, and tool results | `session/turn.rs`, `session/turn/` |
//! | Execution control and stopping decisions | `session/turn_execution.rs`, `session/turn_execution/` |
//! | Local and remote compaction | `compact.rs`, `compact/` |
//! | Tool dispatch and Code Mode | `tools/router.rs`, `tools/registry.rs`, `tools/code_mode/` |
//! | Process lifecycle | `unified_exec/` |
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
mod codex_thread;
pub mod compact;
pub(crate) use codex_runtime_config::config_lock;
pub use codex_thread::BackgroundTerminalInfo;
pub use codex_thread::CodexThread;
pub use codex_thread::CodexThreadSettingsOverrides;
pub use codex_thread::ThreadConfigSnapshot;
pub use codex_thread::TryStartTurnIfIdleError;
pub use codex_thread::TryStartTurnIfIdleRejectionReason;
pub use codex_thread::TurnFinalizationTimeout;
pub use elicitation::OutOfBandElicitationLeaseId;
pub use session::turn_context::TurnContext;
mod agent;
mod agent_communication;
pub(crate) use codex_model_client::attestation;
mod codex_delegate;
mod command_canonicalization;
pub use codex_runtime_config::config;
pub mod connectors;
pub mod context;
mod context_manager;
mod digest_writer;
mod elicitation;
mod environment_selection;
pub mod exec;
pub mod exec_env;
mod exec_policy;
mod git_workspace;
mod hook_runtime;
mod hook_mcp_executor;
pub(crate) use codex_model_client::image_preparation;
mod installation_id;

pub(crate) mod mcp;
mod mcp_skill_dependencies;
mod mcp_tool_approval_templates;
mod mcp_tool_exposure;
pub use codex_mcp::SandboxState;
pub use mcp::McpManager;
mod mcp_openai_file;
mod mcp_tool_call;
pub use codex_plugin::mention_syntax::PLUGIN_TEXT_MENTION_SIGIL;
pub use codex_plugin::mention_syntax::TOOL_MENTION_SIGIL;
pub(crate) mod plugins;
#[doc(hidden)]
pub(crate) mod prompt_debug;
#[doc(hidden)]
pub use prompt_debug::build_prompt_input;
pub(crate) mod mentions {
    pub(crate) use crate::plugins::build_connector_slug_counts;
    pub(crate) use crate::plugins::build_skill_name_counts;
    pub(crate) use crate::plugins::collect_explicit_app_ids;
    pub(crate) use crate::plugins::collect_explicit_plugin_mentions;
    pub(crate) use crate::plugins::collect_tool_mentions_from_messages;
}
mod sandbox_tags;
pub mod sandboxing;
mod session_prefix;
mod session_startup_prewarm;
pub mod skills;
pub(crate) use skills::SkillMetadata;
pub(crate) use skills::SkillsService;
pub(crate) use skills::apply_skill_injection_observability;
pub(crate) use skills::build_skill_name_counts;
pub(crate) use skills::collect_explicit_skill_mentions;
pub(crate) use skills::default_skill_metadata_budget;
pub(crate) use skills::injection;
pub(crate) use skills::maybe_emit_implicit_skill_invocation;
pub(crate) use skills::skills_load_input_from_config;
mod stream_events_utils;
pub use codex_tool_artifacts::RetainedCommandOutputPage;
pub use codex_tool_artifacts::image_generation_artifact_path;
pub use codex_tool_artifacts::read_retained_command_output_page;
pub(crate) use codex_conversation::stable_context;
pub(crate) use codex_turn_timing::startup_timing;
pub use codex_turn_timing::startup_timing::StartupPhaseLog;
mod unified_exec;
pub mod windows_sandbox;
pub use client::X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER;
pub use codex_protocol::config_types::ModelProviderAuthInfo;
pub use codex_protocol::models::web_search_action_detail;
pub use codex_protocol::models::web_search_detail;
pub use codex_rollout::state_integration::StateDbHandle;
pub(crate) use codex_conversation::event_mapping;
pub use codex_prompts as review_prompts;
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
pub use thread_manager::local_agent_graph_store_from_state_db;
pub use thread_manager::thread_store_from_config;
pub(crate) mod agents_md;
mod agents_md_manager;
pub use agents_md::DEFAULT_AGENTS_MD_FILENAME;
pub use agents_md::LOCAL_AGENTS_MD_FILENAME;
pub use agents_md::LoadedAgentsMd;
pub use agents_md::project_doc_candidate_filenames;
mod rollout;
pub(crate) mod safety;
mod session_rollout_init_error;
pub mod shell;
pub(crate) mod shell_snapshot;
pub mod spawn;
mod thread_rollout_truncation;
pub use thread_rollout_truncation::truncate_rollout_after_turn_id;
mod scoped_workspace_gate;
pub(crate) use codex_conversation::tool_history;
pub(crate) use codex_conversation::tool_occurrence;
mod tools;
pub(crate) mod turn_diff_tracker;
mod turn_metadata;
#[path = "turn_timing_metrics.rs"]
mod turn_timing;
use codex_command_analysis::validation;
pub use codex_command_analysis::validation::full_dot_five_argv_refusal;
mod validation_resources;
mod validation_task;
mod workspace_operation_gate;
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
pub use rollout::ThreadItem;
pub use rollout::ThreadSortKey;
pub use rollout::ThreadsPage;
pub use rollout::append_thread_name;
pub use rollout::find_archived_thread_path_by_id_str;
pub use rollout::find_thread_meta_by_name_str;
pub use rollout::find_thread_name_by_id;
pub use rollout::find_thread_names_by_ids;
pub use rollout::find_thread_path_by_id_str;
pub use rollout::parse_cursor;
pub use rollout::read_head_for_summary;
pub use rollout::read_session_meta_line;
pub use rollout::rollout_date_parts;
pub use codex_feedback::feedback_tags;
mod invariants;
mod plan_store;
pub mod retry;
mod state;
mod tasks;
mod user_shell_command;

pub use attestation::AttestationContext;
pub use attestation::AttestationProvider;
pub use attestation::GenerateAttestationFuture;
pub use client::ModelClient;
pub use client::ModelClientSession;
pub use client::X_CODEX_INSTALLATION_ID_HEADER;
pub use client::X_CODEX_ROUTING_HINT_HEADER;
pub use client::X_CODEX_TURN_METADATA_HEADER;
pub use client_common::Prompt;
pub use client_common::ResponseEvent;
pub use client_common::ResponseStream;
pub use codex_prompts::REVIEW_PROMPT;
pub use compact::content_items_to_text;
pub use event_mapping::parse_turn_item;
pub use exec_policy::ExecPolicyError;
pub use exec_policy::check_execpolicy_for_warnings;
pub use exec_policy::format_exec_policy_error_with_source;
pub use exec_policy::load_exec_policy;
pub use installation_id::resolve_installation_id;
pub mod otel_init;

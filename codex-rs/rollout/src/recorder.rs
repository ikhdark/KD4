//! Persist Codex session rollouts (.jsonl) so sessions can be replayed or inspected later.

use std::io::Error as IoError;
use std::io::ErrorKind;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::models::BaseInstructions;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tracing::error;
use tracing::warn;

use crate::config::RolloutConfigView;
use codex_git_utils::RepositoryContext;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionContextWindow;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;

const LOG_TARGET: &str = module_path!();

/// Append reopens a file that failed with exactly this text.
pub(crate) const EMPTY_SESSION_FILE: &str = "empty session file";
/// The rollout to resume names another thread than the caller.
pub const RESUME_THREAD_MISMATCH: &str = "resume rollout belongs to a different thread";
const TOOL_MANIFEST_NOT_RECONSTRUCTED: &str = "failed to reconstruct persisted tool manifest";

mod admission;
mod append;
mod captured_item;
mod checkpointed_append;
mod encoding;
mod harness_build;
mod history;
mod lifecycle;
mod new_rollout_file;
mod source_integrity;
mod writer;

pub use admission::RolloutBatchAdmission;
pub use admission::RolloutBatchAdmissionError;
use append::open_rollout_for_append_with_replay;
use append::open_rollout_for_append_with_replay_inner;
use append::sync_rollout_namespace;
pub use checkpointed_append::DurableRolloutAppendOutcome;
pub use checkpointed_append::RolloutAppendCheckpoint;
pub use checkpointed_append::append_checkpointed_session_meta;
pub use checkpointed_append::replay_checkpointed_session_meta;
use encoding::RECORD_TIMESTAMP_FORMAT;
use encoding::RolloutLineRef;
use encoding::timestamp_not_formatted;
pub(crate) use history::RolloutRecordDecoder;
use lifecycle::MaintenanceDecision;
use lifecycle::RolloutLeaseCustody;
pub use lifecycle::RolloutMaintenanceGuard;
use lifecycle::RolloutWriterTask;
use writer::rollout_writer;
pub use captured_item::DiagnosticOriginSource;
pub use harness_build::current_harness_build_info;
pub use source_integrity::ensure_rollout_source_integrity;
pub use source_integrity::is_rollout_reconstruction_notice;
pub use source_integrity::is_rollout_reconstruction_notice_id;
use append::JsonlWriter;
use append::is_unrecoverable_rollout_append_error;
use captured_item::CapturedRolloutArtifact;
use captured_item::CapturedRolloutItem;
use captured_item::CapturedRolloutPayload;
use crate::recorder::append::opening::AppendWriterTiming;
use harness_build::initial_harness_build_info;
use new_rollout_file::LogFileInfo;
use new_rollout_file::precompute_log_file_info;
use source_integrity::RECONSTRUCTION_NOTICE_ID_BASE;

/// Writes canonical session rollout items to JSONL.
///
/// Rollouts are recorded as JSONL and can be inspected with tools such as:
///
/// ```text
/// $ jq -C . ~/.codex/sessions/rollout-2025-05-07T17-24-21-5973b6c0-94b8-487b-a530-2aeb6098ae0e.jsonl
/// $ fx ~/.codex/sessions/rollout-2025-05-07T17-24-21-5973b6c0-94b8-487b-a530-2aeb6098ae0e.jsonl
/// ```
#[derive(Clone)]
pub struct RolloutRecorder {
    tx: Sender<RolloutCmd>,
    writer_task: Arc<RolloutWriterTask>,
    pub(crate) rollout_path: PathBuf,
}

#[derive(Clone)]
pub struct RolloutRecorderParams {
    session_id: SessionId,
    conversation_id: ThreadId,
    forked_from_id: Option<ThreadId>,
    parent_thread_id: Option<ThreadId>,
    source: Box<SessionSource>,
    thread_source: Option<ThreadSource>,
    originator: String,
    base_instructions: BaseInstructions,
    dynamic_tools: Vec<DynamicToolSpec>,
    selected_capability_roots: Vec<SelectedCapabilityRoot>,
    initial_window_id: Option<String>,
}

enum RecorderStart {
    Create(RolloutRecorderParams),
    Resume {
        path: PathBuf,
        writer: JsonlWriter,
        manifests: crate::ToolManifestDictionary,
        thread_id: ThreadId,
    },
}

enum RolloutCmd {
    AddItems {
        items: Vec<CapturedRolloutItem>,
    },
    Persist {
        ack: oneshot::Sender<std::io::Result<()>>,
    },
    /// Ensure all prior writes are processed; respond when flushed. A durable
    /// flush also waits for the written bytes to reach stable storage.
    Flush {
        ack: oneshot::Sender<std::io::Result<()>>,
        durable: bool,
        requested_at: Option<std::time::Instant>,
    },
    Shutdown {
        ack: oneshot::Sender<std::io::Result<()>>,
    },
    Discard {
        ack: oneshot::Sender<()>,
    },
    Maintenance {
        ack: oneshot::Sender<std::io::Result<()>>,
        decision: oneshot::Receiver<MaintenanceDecision>,
        preserve_bytes: bool,
        publication_order: Arc<tokio::sync::OwnedMutexGuard<()>>,
    },
}

const MAX_PENDING_ROLLOUT_BYTES: usize = 64 * 1024 * 1024;

impl RolloutRecorderParams {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        conversation_id: ThreadId,
        forked_from_id: Option<ThreadId>,
        parent_thread_id: Option<ThreadId>,
        source: SessionSource,
        thread_source: Option<ThreadSource>,
        originator: String,
        base_instructions: BaseInstructions,
        dynamic_tools: Vec<DynamicToolSpec>,
    ) -> Self {
        Self {
            session_id: conversation_id.into(),
            conversation_id,
            forked_from_id,
            parent_thread_id,
            source: Box::new(source),
            thread_source,
            originator,
            base_instructions,
            dynamic_tools,
            selected_capability_roots: Vec::new(),
            initial_window_id: None,
        }
    }

    pub fn with_session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = session_id;
        self
    }

    pub fn with_selected_capability_roots(
        mut self,
        selected_capability_roots: Vec<SelectedCapabilityRoot>,
    ) -> Self {
        self.selected_capability_roots = selected_capability_roots;
        self
    }

    pub fn with_initial_window_id(mut self, initial_window_id: String) -> Self {
        self.initial_window_id = Some(initial_window_id);
        self
    }
}

impl RolloutRecorder {
    /// Create a recorder under the thread-store lease retained through writer shutdown.
    ///
    /// `None` means the caller has no observation and preserves the normal discovery path.
    /// `Some(None)` records a known absence without probing again.
    pub async fn new_with_writer_lease(
        config: &impl RolloutConfigView,
        params: RolloutRecorderParams,
        known_repository_context: Option<Option<RepositoryContext>>,
        lease: Arc<std::fs::File>,
    ) -> std::io::Result<Self> {
        Self::start(config, RecorderStart::Create(params), known_repository_context, lease)
    }

    pub async fn resume_and_load_with_writer_lease(
        config: &impl RolloutConfigView,
        path: PathBuf,
        expected_thread: ThreadId,
        lease: Arc<std::fs::File>,
    ) -> std::io::Result<(Self, Vec<RolloutItem>)> {
        let mut items = Vec::new();
        let mut manifests = crate::ToolManifestDictionary::default();
        let (path, writer, integrity) =
            open_rollout_for_append_with_replay(&path, Some(expected_thread), |item, _| {
                if let RolloutItem::ToolManifest(manifest) = &item
                    && let Err(error) = manifests.apply(manifest)
                {
                    warn!(%error, "{TOOL_MANIFEST_NOT_RECONSTRUCTED}");
                }
                // Append preflight still verifies and enrolls every payload, but
                // diagnostic snapshots are not part of the resumed history.
                if !matches!(item, RolloutItem::ContextReplay { .. }) {
                    items.push(item);
                }
            })
            .await?;
        let (_, errors, partial_tail, unresolved_payloads) = integrity
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, EMPTY_SESSION_FILE))?;
        Self::append_reconstruction_notice(&mut items, errors, partial_tail, unresolved_payloads);
        let recorder = Self::start(
            config,
            RecorderStart::Resume { path, writer, manifests, thread_id: expected_thread },
            None,
            lease,
        )?;
        Ok((recorder, items))
    }

    fn start(
        config: &impl RolloutConfigView,
        params: RecorderStart,
        known_repository_context: Option<Option<RepositoryContext>>,
        writer_lease: Arc<std::fs::File>,
    ) -> std::io::Result<Self> {
        // Session metadata and turn identity both record the executable hash;
        // start it now rather than on the first turn.
        codex_utils_build_info::prehash_executable();
        let _ = codex_protocol::timing::observations::prepare_terminal_lane();
        let _ = codex_protocol::timing::observations::prepare_runtime_async_lane();
        let (writer, deferred_log_file_info, rollout_path, meta, tool_manifests, thread_id) = match params {
            RecorderStart::Create(RolloutRecorderParams {
                session_id,
                conversation_id,
                forked_from_id,
                parent_thread_id,
                source,
                thread_source,
                originator,
                base_instructions,
                dynamic_tools,
                selected_capability_roots,
                initial_window_id,
            }) => {
                let log_file_info = precompute_log_file_info(config, conversation_id)?;
                let path = log_file_info.path.clone();
                let thread_id = log_file_info.conversation_id;
                let started_at = log_file_info.timestamp;

                let timestamp = started_at
                    .to_offset(time::UtcOffset::UTC)
                    .format(RECORD_TIMESTAMP_FORMAT)
                    .map_err(timestamp_not_formatted)?;

                let session_meta = SessionMeta {
                    session_id,
                    id: thread_id,
                    forked_from_id,
                    parent_thread_id,
                    timestamp,
                    cwd: config.cwd().to_path_buf(),
                    originator,
                    cli_version: env!("CARGO_PKG_VERSION").to_string(),
                    // The first metadata write fills in the executable hash,
                    // which recorder creation started computing.
                    harness_build: Some(initial_harness_build_info()),
                    agent_nickname: source.get_nickname(),
                    agent_role: source.get_agent_role(),
                    agent_path: source.get_agent_path().map(Into::into),
                    source: *source,
                    thread_source,
                    model_provider: Some(codex_model_provider_info::OPENAI_PROVIDER_ID.to_string()),
                    base_instructions: Some(base_instructions),
                    dynamic_tools: if dynamic_tools.is_empty() {
                        None
                    } else {
                        Some(dynamic_tools)
                    },
                    selected_capability_roots,
                    context_window: initial_window_id.map(SessionContextWindow::new),
                };

                (
                    None,
                    Some(log_file_info),
                    path,
                    Some(session_meta),
                    crate::ToolManifestDictionary::default(),
                    thread_id,
                )
            }
            RecorderStart::Resume { path, writer, manifests, thread_id } => {
                (Some(writer), None, path, None, manifests, thread_id)
            }
        };

        // Clone the cwd for the spawned task to collect git info asynchronously
        let cwd = config.cwd().to_path_buf();

        // A reasonably-sized bounded channel. If the buffer fills up the send
        // future will yield, which is fine â€“ we only need to ensure we do not
        // perform *blocking* I/O on the caller's thread.
        let (tx, rx) = mpsc::channel::<RolloutCmd>(256);
        // Spawn a Tokio task that owns the file handle and performs async
        // writes. Using `tokio::fs::File` keeps everything on the async I/O
        // driver instead of blocking the runtime.
        let writer_task = Arc::new(RolloutWriterTask::new(writer_lease));
        let writer_task_for_spawn = Arc::clone(&writer_task);
        let rollout_path_for_spawn = rollout_path.clone();
        let lease_custody = RolloutLeaseCustody(Arc::clone(&writer_task));
        use codex_protocol::timing::observations;
        let mut lifecycle = observations::runtime_async_enabled().then(|| {
            observations::Span::start_queued(
                "rollout_writer_lifecycle",
                &thread_id.to_string(),
                "",
                &crate::diagnostic_revision::store_id(&rollout_path),
                serde_json::json!({
                    "resumed": writer.is_some(),
                    "scope": "background_writer_loop_not_durability_or_lease_release",
                }),
            )
        });
        let handle = tokio::task::spawn(async move {
            let _lease_custody = lease_custody;
            // Keep queued commands and their replies alive until any terminal
            // error is observable, even when the writer loop exits via `?`.
            let mut rx = rx;
            let result = rollout_writer(
                writer,
                deferred_log_file_info,
                &mut rx,
                meta,
                cwd,
                known_repository_context,
                rollout_path_for_spawn.clone(),
                thread_id,
                tool_manifests,
                Arc::clone(&writer_task_for_spawn),
                &mut lifecycle,
            )
            .await;
            if let Err(err) = &result {
                writer::WriterExit::Error(err).finish(&mut lifecycle);
                // This is the terminal background-task failure path. Normal I/O failures stay inside
                // `rollout_writer`, are reported through command acks, and leave items buffered for retry.
                writer_task_for_spawn.mark_failed(Arc::clone(err));
                drop(rx);
                error!(
                    "rollout writer task failed for {}: {err}; error_kind={:?}; raw_os_error={:?}",
                    rollout_path_for_spawn.display(),
                    err.kind(),
                    err.raw_os_error()
                );
            }
        });
        writer_task.set_handle(handle);

        Ok(Self {
            tx,
            writer_task,
            rollout_path,
        })
    }

    pub fn rollout_path(&self) -> &Path {
        self.rollout_path.as_path()
    }
}

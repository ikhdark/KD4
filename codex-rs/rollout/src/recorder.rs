//! Persist Codex session rollouts (.jsonl) so sessions can be replayed or inspected later.

use std::fs::File;
use std::io::Error as IoError;
use std::io::ErrorKind;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::capabilities::SelectedCapabilityRoot;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::models::BaseInstructions;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio::sync::oneshot;
use tracing::error;
use tracing::warn;

use super::SESSIONS_SUBDIR;
use super::compression;
use crate::config::RolloutConfigView;
use crate::payload_artifact::AppendPayloadTiming;
use codex_git_utils::RepositoryContext;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::SessionContextWindow;
use codex_protocol::protocol::SessionMeta;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::ThreadSource;

const RECONSTRUCTION_NOTICE_ID_BASE: &str = "msg_rollout_gap";

const LOG_TARGET: &str = module_path!();

mod admission;
mod append;
mod checkpointed_append;
#[cfg(windows)]
mod direct_append;
mod encoding;
mod history;
mod lifecycle;
mod writer;

pub use admission::RolloutBatchAdmissionError;
pub use append::append_rollout_item_to_path;
use append::open_rollout_for_append_with_replay;
use append::open_rollout_for_append_with_replay_inner;
use append::sync_rollout_namespace;
pub use checkpointed_append::DurableRolloutAppendOutcome;
pub use checkpointed_append::RolloutAppendCheckpoint;
pub use checkpointed_append::append_checkpointed_session_meta;
pub use checkpointed_append::replay_checkpointed_session_meta;
#[cfg(windows)]
use encoding::InlineRolloutLine;
use encoding::RolloutLineRef;
pub(crate) use history::RolloutRecordDecoder;
use lifecycle::MaintenanceDecision;
use lifecycle::RolloutLeaseCustody;
pub use lifecycle::RolloutMaintenanceGuard;
use lifecycle::RolloutWriterTask;
use writer::rollout_writer;

/// Reserved loader-owned identity; provider output must not claim this namespace.
pub fn is_rollout_reconstruction_notice_id(id: &str) -> bool {
    id.starts_with("msg_rollout_gap_")
}

/// Reconstruction integrity is global source evidence, not a turn-local message.
/// Text alone (including a quoted gap tag) never grants this lifecycle.
pub fn is_rollout_reconstruction_notice(item: &codex_protocol::models::ResponseItem) -> bool {
    matches!(item, codex_protocol::models::ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && is_rollout_reconstruction_notice_id(id))
}

/// Consumers that cannot represent partial source integrity must fail explicitly,
/// not project a surviving terminal boundary as a complete history.
pub fn ensure_rollout_source_integrity(items: &[RolloutItem]) -> std::io::Result<()> {
    let partial = items.iter().any(|item| match item {
        RolloutItem::ResponseItem(item) => is_rollout_reconstruction_notice(item),
        RolloutItem::Compacted(item) => item
            .replacement_history
            .iter()
            .any(is_rollout_reconstruction_notice),
        _ => false,
    });
    if partial {
        Err(IoError::new(
            ErrorKind::InvalidData,
            "rollout history has known reconstruction gaps; partial source integrity cannot be represented by this API view",
        ))
    } else {
        Ok(())
    }
}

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
pub enum RolloutRecorderParams {
    Create {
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
    },
    Resume {
        path: PathBuf,
    },
}

/// A native append can establish origin; copied (including unattributed)
/// history must not acquire a new origin at its destination.
pub enum DiagnosticOriginSource {
    Unknown,
    Fresh(ThreadId),
    Captured(DiagnosticOrigin),
    /// Call provenance only; keep normal history admission and timestamps.
    Sampled(DiagnosticOrigin),
    Copied(DiagnosticOrigins),
}

impl DiagnosticOriginSource {
    pub fn origin_for(
        &self,
        index: usize,
        item: &RolloutItem,
        timestamp: chrono::DateTime<chrono::Utc>,
    ) -> Option<DiagnosticOrigin> {
        if !item.is_origin_diagnostic() {
            return None;
        }
        match self {
            Self::Unknown => None,
            Self::Fresh(_) if matches!(item, RolloutItem::ResponseItem(_)) => None,
            Self::Fresh(thread_id) => Some(DiagnosticOrigin::new(*thread_id, timestamp)),
            Self::Captured(origin) if index == 0 && matches!(item, RolloutItem::EventMsg(_)) => {
                Some(origin.clone())
            }
            Self::Sampled(origin) if index == 0 && matches!(item, RolloutItem::ResponseItem(_)) => {
                Some(origin.clone())
            }
            Self::Captured(_) | Self::Sampled(_) => None,
            Self::Copied(origins) => origins.get(&index).cloned(),
        }
    }
}

/// A rollout item paired with the instant it was handed to the recorder.
///
/// Records are coalesced and flushed in batches, and a batch can be rebased or
/// retried before it lands. Stamping at write time gave every record in a batch
/// the flush time instead of its own, so a record's timestamp described when
/// the writer got around to it rather than when it happened.
#[derive(Clone, Debug)]
struct CapturedRolloutItem {
    captured_at: OffsetDateTime,
    item: CapturedRolloutPayload,
    diagnostic_origin: Option<Box<DiagnosticOrigin>>,
    // Shared batch admission follows canonical records from enqueue through
    // persistence, including retries and in-place manifest compaction.
    admission: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

#[derive(Clone, Debug)]
enum CapturedRolloutPayload {
    Canonical(Arc<RolloutItem>),
    Artifact(Arc<CapturedRolloutArtifact>),
}

#[derive(Debug)]
struct CapturedRolloutArtifact {
    line: Vec<u8>,
    // Custody covers publication, queueing, retries and terminal durability.
    _retention: File,
    _sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
}

impl CapturedRolloutItem {
    fn new(item: RolloutItem, captured_at: OffsetDateTime) -> Self {
        Self {
            captured_at,
            item: CapturedRolloutPayload::Canonical(Arc::new(item)),
            diagnostic_origin: None,
            admission: None,
        }
    }

    fn canonical_item(&self) -> Option<&RolloutItem> {
        match &self.item {
            CapturedRolloutPayload::Canonical(item) => Some(item.as_ref()),
            CapturedRolloutPayload::Artifact(_) => None,
        }
    }

    /// Keeps the original capture time while replacing the payload, for the
    /// manifest encoding that rewrites an item in place.
    fn with_item(&self, item: RolloutItem) -> Self {
        Self {
            captured_at: self.captured_at,
            item: CapturedRolloutPayload::Canonical(Arc::new(item)),
            diagnostic_origin: self.diagnostic_origin.clone(),
            admission: self.admission.clone(),
        }
    }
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
        publication_order: Option<Arc<tokio::sync::OwnedMutexGuard<()>>>,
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
        Self::Create {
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
        if let Self::Create { session_id: id, .. } = &mut self {
            *id = session_id;
        }
        self
    }

    pub fn with_selected_capability_roots(
        mut self,
        selected_capability_roots: Vec<SelectedCapabilityRoot>,
    ) -> Self {
        if let Self::Create {
            selected_capability_roots: roots,
            ..
        } = &mut self
        {
            *roots = selected_capability_roots;
        }
        self
    }

    pub fn with_initial_window_id(mut self, initial_window_id: String) -> Self {
        if let Self::Create {
            initial_window_id: window_id,
            ..
        } = &mut self
        {
            *window_id = Some(initial_window_id);
        }
        self
    }

    pub fn resume(path: PathBuf) -> Self {
        Self::Resume { path }
    }
}


fn initial_harness_build_info() -> codex_protocol::protocol::SessionBuildInfo {
    let build = codex_utils_build_info::BuildInfo::current();
    codex_protocol::protocol::SessionBuildInfo {
        version: build.version.to_string(),
        commit: build.commit.to_string(),
        dirty: build.dirty.to_string(),
        profile: build.profile.to_string(),
        built: build.built.to_string(),
        executable_sha256: None,
        token_accounting: [
            (
                "local_input_estimate",
                "utf8_bytes_div4_ceil_v1",
                "complete_serialized_logical_prompt",
            ),
            (
                "logical_category_tokens",
                "utf8_bytes_div4_ceil_v1",
                "sum_of_independently_rounded_category_fragments",
            ),
            (
                "canonical_tool_tokens",
                "utf8_bytes_div4_ceil_v1",
                "canonical_tool_text_plus_nontext_estimates",
            ),
            (
                "model_facing_tool_tokens",
                "utf8_bytes_div4_ceil_v1",
                "rendered_model_packet_plus_nontext_estimates",
            ),
            (
                "projection_text_budget",
                "o200k_base_count_ordinary_v1",
                "rendered_text",
            ),
            (
                "provider_input_tokens",
                "provider_reported_tokenizer_unknown",
                "provider_request_input",
            ),
        ]
        .into_iter()
        .map(|(name, estimator, scope)| {
            (
                name.to_string(),
                codex_protocol::protocol::SessionTokenMeasurement {
                    estimator: estimator.to_string(),
                    scope: scope.to_string(),
                },
            )
        })
        .collect(),
    }
}

/// Current process identity, not the process that originally created a resumed
/// rollout. First use can hash the executable; call from a blocking worker.
pub fn current_harness_build_info() -> codex_protocol::protocol::SessionBuildInfo {
    static CURRENT: std::sync::LazyLock<codex_protocol::protocol::SessionBuildInfo> =
        std::sync::LazyLock::new(|| {
            let mut build = initial_harness_build_info();
            build.executable_sha256 =
                codex_utils_build_info::executable_identity_sha256().map(str::to_owned);
            build
        });
    CURRENT.clone()
}

impl RolloutRecorder {
    /// Attempt to create a new [`RolloutRecorder`].
    ///
    /// For newly created sessions, this precomputes path/metadata and defers
    /// file creation/open until an explicit `persist()` call.
    ///
    /// For resumed sessions, this immediately opens the existing rollout file.
    pub async fn new(
        config: &impl RolloutConfigView,
        params: RolloutRecorderParams,
    ) -> std::io::Result<Self> {
        Self::new_with_repository_context(config, params, None).await
    }

    /// Creates a recorder while optionally reusing repository context discovered by the caller.
    ///
    /// `None` means the caller has no observation and preserves the normal discovery path.
    /// `Some(None)` records a known absence without probing again.
    pub async fn new_with_repository_context(
        config: &impl RolloutConfigView,
        params: RolloutRecorderParams,
        known_repository_context: Option<Option<RepositoryContext>>,
    ) -> std::io::Result<Self> {
        Self::new_with_resume_state(config, params, known_repository_context, None, None).await
    }

    /// Thread-store entrypoint; the background writer retains ownership through shutdown.
    pub async fn new_with_writer_lease(
        config: &impl RolloutConfigView,
        params: RolloutRecorderParams,
        known_repository_context: Option<Option<RepositoryContext>>,
        lease: Arc<std::fs::File>,
    ) -> std::io::Result<Self> {
        Self::new_with_resume_state(config, params, known_repository_context, None, Some(lease))
            .await
    }

    pub async fn resume_and_load_with_writer_lease(
        config: &impl RolloutConfigView,
        path: PathBuf,
        expected_thread: ThreadId,
        lease: Option<Arc<std::fs::File>>,
    ) -> std::io::Result<(Self, Vec<RolloutItem>)> {
        let mut items = Vec::new();
        let mut manifests = crate::ToolManifestDictionary::default();
        let (path, writer, integrity) =
            open_rollout_for_append_with_replay(&path, Some(expected_thread), |item, _| {
                if let RolloutItem::ToolManifest(manifest) = &item
                    && let Err(error) = manifests.apply(manifest)
                {
                    warn!(%error, "failed to reconstruct persisted tool manifest");
                }
                // Append preflight still verifies and enrolls every payload, but
                // diagnostic snapshots are not part of the resumed history.
                if !matches!(item, RolloutItem::ContextReplay { .. }) {
                    items.push(item);
                }
            })
            .await?;
        let (_, errors, partial_tail, unresolved_payloads) = integrity
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "empty session file"))?;
        Self::append_reconstruction_notice(&mut items, errors, partial_tail, unresolved_payloads);
        let recorder = Self::new_with_resume_state(
            config,
            RolloutRecorderParams::resume(path),
            None,
            Some((writer, manifests, expected_thread)),
            lease,
        )
        .await?;
        Ok((recorder, items))
    }

    async fn new_with_resume_state(
        config: &impl RolloutConfigView,
        params: RolloutRecorderParams,
        known_repository_context: Option<Option<RepositoryContext>>,
        resumed: Option<(JsonlWriter, crate::ToolManifestDictionary, ThreadId)>,
        writer_lease: Option<Arc<std::fs::File>>,
    ) -> std::io::Result<Self> {
        // Session metadata and turn identity both record the executable hash;
        // start it now rather than on the first turn.
        codex_utils_build_info::prehash_executable();
        let _ = codex_protocol::timing::observations::prepare_terminal_lane();
        let _ = codex_protocol::timing::observations::prepare_runtime_async_lane();
        let (writer, deferred_log_file_info, rollout_path, meta, tool_manifests, thread_id) = match params {
            RolloutRecorderParams::Create {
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
            } => {
                let log_file_info = precompute_log_file_info(config, conversation_id)?;
                let path = log_file_info.path.clone();
                let thread_id = log_file_info.conversation_id;
                let started_at = log_file_info.timestamp;

                let timestamp_format: &[FormatItem] = format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                );
                let timestamp = started_at
                    .to_offset(time::UtcOffset::UTC)
                    .format(timestamp_format)
                    .map_err(|e| IoError::other(format!("failed to format timestamp: {e}")))?;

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
                    Some(thread_id),
                )
            }
            RolloutRecorderParams::Resume { path } => {
                let (path, writer, tool_manifests, thread_id) = if let Some((writer, manifests, thread_id)) = resumed {
                    (path, writer, manifests, Some(thread_id))
                } else {
                    let mut tool_manifests = crate::ToolManifestDictionary::default();
                    let (path, writer, integrity) = open_rollout_for_append_with_replay(
                        path.as_path(), None, |item, _| {
                            if let RolloutItem::ToolManifest(manifest) = item
                                && let Err(err) = tool_manifests.apply(&manifest)
                            {
                                warn!(%err, "failed to reconstruct persisted tool manifest");
                            }
                        },
                    ).await?;
                    (path, writer, tool_manifests, integrity.and_then(|(id, ..)| id))
                };
                (Some(writer), None, path, None, tool_manifests, thread_id)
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
        let writer_task = Arc::new(RolloutWriterTask::new());
        *writer_task
            .writer_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = writer_lease;
        let writer_task_for_spawn = Arc::clone(&writer_task);
        let rollout_path_for_spawn = rollout_path.clone();
        let lease_custody = RolloutLeaseCustody(Arc::clone(&writer_task));
        use codex_protocol::timing::observations;
        let mut lifecycle = observations::runtime_async_enabled().then(|| {
            observations::Span::start_queued(
                "rollout_writer_lifecycle",
                &thread_id.map(|id| id.to_string()).unwrap_or_default(),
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
            if let Some(lifecycle) = lifecycle {
                match &result {
                    Ok(reason) => lifecycle.finish(reason, serde_json::Value::Null),
                    Err(err) => lifecycle.finish("error", serde_json::json!({
                        "error_kind": format!("{:?}", err.kind()),
                    })),
                }
            }
            if let Err(err) = &result {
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

struct LogFileInfo {
    /// Full path to the rollout file.
    path: PathBuf,

    /// Session ID (also embedded in filename).
    conversation_id: ThreadId,

    /// Timestamp for the start of the session.
    timestamp: OffsetDateTime,
}

fn precompute_log_file_info(
    config: &impl RolloutConfigView,
    conversation_id: ThreadId,
) -> std::io::Result<LogFileInfo> {
    // Use the same UTC instant for the directory, filename, and SessionMeta.
    // A local wall clock can repeat (or move backwards) without leaving
    // enough information in a legacy filename to recover the true instant.
    let timestamp = OffsetDateTime::now_utc();
    let mut dir = config.codex_home().to_path_buf();
    dir.push(SESSIONS_SUBDIR);
    dir.push(timestamp.year().to_string());
    dir.push(format!("{:02}", u8::from(timestamp.month())));
    dir.push(format!("{:02}", timestamp.day()));

    // Custom format for YYYY-MM-DDThh-mm-ss. Use `-` instead of `:` for
    // compatibility with filesystems that do not allow colons in filenames.
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let date_str = timestamp
        .format(format)
        .map_err(|e| IoError::other(format!("failed to format timestamp: {e}")))?;

    let filename = format!("rollout-{date_str}-{conversation_id}.jsonl");

    let path = dir.join(filename);

    Ok(LogFileInfo {
        path,
        conversation_id,
        timestamp,
    })
}

#[derive(Default)]
struct AppendWriterTiming {
    payload: AppendPayloadTiming,
    lock: Duration,
    preflight: Duration,
    decode: Duration,
    replay_discard: Duration,
    writer_materialize: Duration,
    source_revision: Option<crate::diagnostic_revision::Revision>,
}

struct JsonlWriter {
    path: PathBuf,
    file: tokio::fs::File,
    /// End of this handle's last successful append. It was established under
    /// the rollout write lock, so no other append was in flight and no rollback
    /// can cut below it. Every append attempt clears it first.
    settled_end: Option<u64>,
    /// `settled_end` as covered by the last successful `sync_data` on this
    /// handle, with no append attempted through it since.
    synced_end: Option<u64>,
    /// Normalized index stream observed under the append protocol, paired
    /// with its physical frontier. Never a proof of payload or SQLite state.
    index_checkpoint: Option<(u64, crate::diagnostic_revision::Revision)>,
    _payload_sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
    _append_lock: Arc<compression::RolloutAppendLock>,
    _payload_retention: Arc<std::fs::File>,
}

#[derive(Debug)]
struct RolloutAppendRecoveryError {
    path: PathBuf,
    append_error: IoError,
    recovery_error: IoError,
}

impl std::fmt::Display for RolloutAppendRecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "append to {} failed ({}) and its on-disk state could not be recovered ({}); retry is \
             unsafe",
            self.path.display(),
            self.append_error,
            self.recovery_error
        )
    }
}

impl std::error::Error for RolloutAppendRecoveryError {}

fn is_unrecoverable_rollout_append_error(err: &IoError) -> bool {
    err.get_ref()
        .and_then(|source| source.downcast_ref::<RolloutAppendRecoveryError>())
        .is_some()
}




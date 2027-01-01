//! Loads or streams a rollout's history through the canonical reader.

mod record_decoder;

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use codex_protocol::ThreadId;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tracing::trace;

use crate::compression;
use crate::history_gap::Cause;
use crate::history_gap::Integrity;
use crate::payload_artifact::time_append_stage;

use super::AppendWriterTiming;
use super::RECONSTRUCTION_NOTICE_ID_BASE;
use super::RolloutRecorder;
pub(crate) use record_decoder::RolloutRecordDecoder;
use record_decoder::discard_verified_replay_capture;

const UNRESOLVED_PAYLOAD_GUIDANCE: &str = " Unresolved payload artifacts are record bodies under rollout-payloads/ that are missing or failed verification; restoring those exact files restores the records.";
const RECONSTRUCTION_GAP_GUIDANCE: &str = "Missing records may include user constraints, context, rollback markers, or tool results. Do not treat this reconstruction as complete evidence or assume external effects were undone; reconcile affected work before relying on it.";

impl RolloutRecorder {
    /// Load valid records plus a bounded, synthetic reconstruction notice when
    /// operational records were skipped. Diagnostic ContextReplay snapshots are
    /// excluded (including their referenced bodies); use for_each_rollout_item
    /// for supported diagnostic records and payload-integrity inspection.
    /// Keeping the notice in the existing history carrier
    /// makes gaps visible even to consumers that discard the diagnostic count.
    /// It is not written back to the source rollout by this read.
    pub async fn load_rollout_items(
        path: &Path,
    ) -> std::io::Result<(Vec<RolloutItem>, Option<ThreadId>, usize)> {
        let (items, thread_id, errors, _, _) = Self::load_rollout_items_inner(path, false, false).await?;
        Ok((items, thread_id, errors))
    }

    /// Operational history and exact diagnostic origins observed by one reader.
    pub async fn load_rollout_items_with_origins(
        path: &Path,
        capture_payload_versions: bool,
    ) -> std::io::Result<(
        Vec<RolloutItem>,
        Option<ThreadId>,
        usize,
        Vec<crate::PayloadDependencyVersion>,
        DiagnosticOrigins,
    )> {
        Self::load_rollout_items_inner(path, capture_payload_versions, true).await
    }

    async fn load_rollout_items_inner(
        path: &Path,
        capture_payload_versions: bool,
        capture_origins: bool,
    ) -> std::io::Result<(
        Vec<RolloutItem>,
        Option<ThreadId>,
        usize,
        Vec<crate::PayloadDependencyVersion>,
        DiagnosticOrigins,
    )> {
        Self::load_rollout_items_observed(path, capture_payload_versions, capture_origins, |_, _| {}).await
    }

    pub(crate) async fn load_rollout_items_observed(
        path: &Path,
        capture_payload_versions: bool,
        capture_origins: bool,
        mut observe: impl FnMut(&RolloutItem, usize),
    ) -> std::io::Result<(
        Vec<RolloutItem>,
        Option<ThreadId>,
        usize,
        Vec<crate::PayloadDependencyVersion>,
        DiagnosticOrigins,
    )> {
        let mut items = Vec::new();
        let mut origins = DiagnosticOrigins::new();
        let (thread_id, integrity, versions) =
            Self::visit_rollout_with_origins(
                path,
                false,
                capture_payload_versions,
                true,
                capture_origins,
                None,
                |item, record_number, origin| {
                    observe(&item, record_number);
                    if !matches!(item, RolloutItem::ContextReplay { .. }) {
                        if let Some(origin) = origin {
                            origins.insert(items.len(), origin);
                        }
                        items.push(item);
                    }
                },
            )
            .await?;
        let parse_errors = integrity.parse_errors;
        tracing::debug!(target: super::LOG_TARGET,
            "Resumed rollout with {} items, thread ID: {:?}, parse errors: {}",
            items.len(),
            thread_id,
            parse_errors,
        );
        Self::append_reconstruction_notice(&mut items, integrity);
        Ok((items, thread_id, parse_errors, versions, origins))
    }

    pub(super) fn append_reconstruction_notice(
        items: &mut Vec<RolloutItem>,
        integrity: Integrity,
    ) {
        let Integrity { parse_errors, unresolved_payloads, first_gap } = integrity;
        if parse_errors > 0 {
            // A reference whose payload body is unreadable keeps its slot as a parse
            // error, but restoring that body restores the record: it is not malformed.
            let malformed_records = parse_errors.saturating_sub(unresolved_payloads);
            let (skipped, payload_integrity, payload_guidance) = if unresolved_payloads == 0 {
                ("malformed", String::new(), "")
            } else {
                (
                    "unreadable",
                    format!(", unresolved_payload_artifacts={unresolved_payloads}"),
                    UNRESOLVED_PAYLOAD_GUIDANCE,
                )
            };
            let detail = first_gap.map(|gap| format!("\n{gap}")).unwrap_or_default();
            items.push(RolloutItem::ResponseItem(
                codex_protocol::models::ResponseItem::Message {
                    id: Some(codex_protocol::ResponseItemId::new(RECONSTRUCTION_NOTICE_ID_BASE)),
                    role: "developer".to_string(),
                    content: vec![codex_protocol::models::ContentItem::InputText {
                        text: format!(
                            "<rollout_reconstruction_gap>\nHistory is incomplete: {parse_errors} {skipped} rollout records were skipped. Integrity: malformed_records={malformed_records}{payload_integrity}, complete=false.{payload_guidance} {RECONSTRUCTION_GAP_GUIDANCE}{detail}\n</rollout_reconstruction_gap>"
                        ),
                    }],
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                },
            ));
        }
    }

    /// Stream reconstructable history records with the same zero-based item
    /// indices and skipped-record count as the in-memory loader.
    pub async fn visit_rollout_history(
        path: &Path,
        visit: impl FnMut(usize, RolloutItem),
    ) -> std::io::Result<usize> {
        Self::visit_projectable_rollout_history(path, false, visit).await.map(|(errors, _)| errors)
    }

    /// Return the versions sampled at hydration for an optional warm projection.
    pub async fn visit_rollout_history_with_dependencies(
        path: &Path,
        visit: impl FnMut(usize, RolloutItem),
    ) -> std::io::Result<(usize, Vec<crate::PayloadDependencyVersion>)> {
        Self::visit_projectable_rollout_history(path, true, visit).await
    }

    async fn visit_projectable_rollout_history(
        path: &Path,
        capture_dependencies: bool,
        mut visit: impl FnMut(usize, RolloutItem),
    ) -> std::io::Result<(usize, Vec<crate::PayloadDependencyVersion>)> {
        let mut index = 0usize;
        let (_, integrity, dependencies) = Self::visit_rollout_with_origins(
            path, false, capture_dependencies, true, false, None,
            |item, _, _| {
                if !matches!(item, RolloutItem::ContextReplay { .. }) {
                    visit(index, item);
                    index += 1;
                }
            },
        ).await?;
        Ok((integrity.parse_errors, dependencies))
    }

    /// Visit each decoded rollout item without retaining the full rollout in memory.
    pub async fn for_each_rollout_item<F>(
        path: &Path,
        mut visit: F,
    ) -> std::io::Result<(Option<ThreadId>, usize)>
    where
        F: FnMut(RolloutItem),
    {
        let (thread_id, integrity) = Self::inspect_records(path, false, &mut visit).await?;
        Ok((thread_id, integrity.parse_errors))
    }

    pub(crate) async fn inspect_records(
        path: &Path,
        exclude_context_replay: bool,
        mut visit: impl FnMut(RolloutItem),
    ) -> std::io::Result<(Option<ThreadId>, Integrity)> {
        let (thread_id, integrity, _) = Self::visit_rollout_with_origins(
            path, false, false, exclude_context_replay, false, None, |item, _, _| visit(item),
        ).await?;
        Ok((thread_id, integrity))
    }

    /// Visit each typed item with async backpressure rather than building a
    /// second in-memory history. The consumer must establish source identity
    /// before making any durable effects from the stream.
    pub async fn try_for_each_rollout_item<F, Fut>(
        path: &Path,
        mut visit: F,
    ) -> std::io::Result<(Option<ThreadId>, usize)>
    where
        F: FnMut(RolloutItem) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<()>>,
    {
        let (thread_id, integrity, _) = Self::try_visit_rollout_with_origins(
            path, false, false, true, false, None, |item, _, _| visit(item),
        ).await?;
        Ok((thread_id, integrity.parse_errors))
    }

    pub(super) async fn visit_rollout_with_origins<F>(
        path: &Path,
        enroll_dependencies: bool,
        capture_payload_versions: bool,
        exclude_context_replay: bool,
        capture_origins: bool,
        timing: Option<&mut AppendWriterTiming>,
        mut visit: F,
    ) -> std::io::Result<(
        Option<ThreadId>,
        Integrity,
        Vec<crate::PayloadDependencyVersion>,
    )>
    where
        F: FnMut(RolloutItem, usize, Option<DiagnosticOrigin>),
    {
        Self::try_visit_rollout_with_origins(
            path, enroll_dependencies, capture_payload_versions, exclude_context_replay,
            capture_origins, timing, |item, record, origin| {
                visit(item, record, origin);
                std::future::ready(Ok(()))
            },
        ).await
    }

    /// Binds a checkpoint to the context record that follows it.
    pub fn checkpoint_pair(
        commit_id: &str,
        source_version: u64,
        context: &RolloutItem,
    ) -> std::io::Result<Value> {
        let mut record = serde_json::to_value((commit_id, source_version, context))
            .map_err(IoError::other)?;
        record.sort_all_objects();
        let bytes = serde_json::to_vec(&record).map_err(IoError::other)?;
        Ok(serde_json::json!({
            "version": 1,
            "commit_id": commit_id,
            "expected_source_history_version": source_version,
            "context_sha256": hex::encode(Sha256::digest(bytes)),
        }))
    }

    async fn try_visit_rollout_with_origins<F, Fut>(
        path: &Path,
        enroll_dependencies: bool,
        capture_payload_versions: bool,
        exclude_context_replay: bool,
        capture_origins: bool,
        mut timing: Option<&mut AppendWriterTiming>,
        mut visit: F,
    ) -> std::io::Result<(
        Option<ThreadId>,
        Integrity,
        Vec<crate::PayloadDependencyVersion>,
    )>
    where
        F: FnMut(RolloutItem, usize, Option<DiagnosticOrigin>) -> Fut,
        Fut: std::future::Future<Output = std::io::Result<()>>,
    {
        trace!(target: super::LOG_TARGET, "Resuming rollout from {path:?}");
        let mut decoder = RolloutRecordDecoder { capture_origins, ..Default::default() };
        let mut reader = compression::open_rollout_line_reader(path).await?;
        if exclude_context_replay {
            reader.exclude_context_replay();
        }
        let emit_observation = codex_protocol::timing::observations::prepare_runtime_async_lane();
        // Source evidence belongs to the read, not to the optional timing journal.
        reader.capture_source_revision(false);
        let mut first_gap = None;
        let mut unresolved_payloads = 0usize;
        if capture_payload_versions {
            reader.capture_payload_versions();
        }
        if enroll_dependencies {
            reader.enroll_payload_dependencies();
        }
        use crate::payload_artifact::HydratedRecord;
        let measure_decode = timing.is_some();
        // Never expose a tagged checkpoint to a streaming consumer before
        // its adjacent source state is decoded and verified.
        let mut checkpoint: Option<(RolloutItem, usize, Option<DiagnosticOrigin>)> = None;
        let invalid_pair = |gap: Option<crate::history_gap::HistoryGap>| {
            let detail = gap.map(|gap| format!("; {gap}")).unwrap_or_default();
            IoError::new(ErrorKind::InvalidData,
                format!("incomplete or inconsistent compaction checkpoint/context pair; cannot resume{detail}"))
        };
        while let Some(record) = reader
            .next_record(
                enroll_dependencies || !exclude_context_replay,
                timing.as_mut().map(|t| &mut t.payload),
                decoder.record_number.saturating_add(1),
            )
            .await?
        {
            let reference = record.reference;
            let record = match record.body {
                Ok(body) => body,
                Err(failure) => {
                    decoder.note_unreadable_record();
                    unresolved_payloads = unresolved_payloads.saturating_add(1);
                    first_gap.get_or_insert((decoder.record_number, reference, failure));
                    continue;
                }
            };
            if matches!(&record, HydratedRecord::Text(line) if line.trim().is_empty()) {
                continue;
            }
            // Excluded (operational load) and size-checked (append preflight) replay
            // references keep their record slot without decoding a diagnostic body.
            if (exclude_context_replay || enroll_dependencies)
                && matches!(&record, HydratedRecord::Text(line)
                    if crate::payload_artifact::is_context_replay_reference(line))
            {
                decoder.note_undecoded_record();
                continue;
            }
            // Keep small records on the fast path, but avoid monopolizing an
            // async worker while parsing a large hydrated payload. Decode in
            // sequence and move the decoder/string rather than cloning them.
            const BLOCKING_DECODE_THRESHOLD_BYTES: usize = 256 * 1024;
            let decoded = if let HydratedRecord::Text(line) = &record
                && line.len() < BLOCKING_DECODE_THRESHOLD_BYTES
            {
                time_append_stage(timing.as_mut().map(|t| &mut t.decode), || {
                    decoder.decode(line)
                })
            } else {
                let (returned_decoder, result, measured) = tokio::task::spawn_blocking(move || {
                    let mut decoder = decoder;
                    let mut measured = measure_decode.then(<(Duration, Duration)>::default);
                    let result = match record {
                        HydratedRecord::Text(line) => {
                            time_append_stage(measured.as_mut().map(|t| &mut t.0), || {
                                decoder.decode(&line)
                            })
                        }
                        HydratedRecord::Parsed(mut value) => {
                            decoder.begin_record();
                            // Enrolling Parsed reads are append preflight. Its visitors
                            // use session/tool metadata but never a replay capture.
                            if enroll_dependencies {
                                time_append_stage(measured.as_mut().map(|t| &mut t.1), || {
                                    discard_verified_replay_capture(&mut value);
                                });
                            }
                            time_append_stage(measured.as_mut().map(|t| &mut t.0), || {
                                decoder.decode_value(value)
                            })
                        }
                    };
                    (decoder, result, measured)
                })
                .await
                .map_err(|error| IoError::other(format!("rollout decode task failed: {error}")))?;
                if let (Some(timing), Some((decode, discard))) = (timing.as_mut(), measured) {
                    timing.decode += decode;
                    timing.replay_discard += discard;
                }
                decoder = returned_decoder;
                result
            };
            let decoded = decoded.map_err(|error| {
                let failure = RolloutRecordDecoder::refusal(&error).into();
                match reader.history_gap(decoder.record_number, reference, failure) {
                    Some(gap) => IoError::new(error.kind(), format!("{error}; {gap}")),
                    None => error,
                }
            })?;
            if let Some(item) = decoded {
                if let Some((prior, position, origin)) = checkpoint.take() {
                    let invalid_pair = || invalid_pair(
                        reader.history_gap(position, None, Cause::InvalidCheckpoint.into()),
                    );
                    let RolloutItem::Compacted(compacted) = &prior else {
                        return Err(invalid_pair());
                    };
                    let provenance = &compacted.provenance;
                    let witness = &provenance.operation.request["checkpoint_pair"];
                    let version = witness["expected_source_history_version"].as_u64().ok_or_else(invalid_pair)?;
                    if position + 1 != decoder.record_number
                        || compacted.window_id != provenance.operation_id
                        || !matches!(&item, RolloutItem::AdditionalContextState { version: 1, turn_id, .. }
                            if turn_id == &provenance.turn_id)
                        || Self::checkpoint_pair(&provenance.operation_id, version, &item)? != *witness
                    {
                        return Err(invalid_pair());
                    }
                    visit(prior, position, origin).await?;
                }
                if matches!(&item, RolloutItem::Compacted(_)) {
                    checkpoint = Some((item, decoder.record_number, decoder.diagnostic_origin.take()));
                    continue;
                }
                visit(item, decoder.record_number, decoder.diagnostic_origin.take()).await?;
            } else {
                first_gap.get_or_insert((decoder.record_number, reference, Cause::MalformedRecord.into()));
            }
        }
        // The writer appends both records of a pair at once. A checkpoint that ends the
        // rollout was cut off with its partner, and the history before it still applies.
        let first_gap = first_gap.and_then(|(record, reference, failure)| {
            reader.history_gap(record, reference, failure)
        });
        if let Some((_, position, _)) = checkpoint && position != decoder.record_number {
            return Err(invalid_pair(first_gap.or_else(|| {
                reader.history_gap(position, None, Cause::InvalidCheckpoint.into())
            })));
        }
        let thread_id = decoder.finish(path)?;
        if emit_observation && let Some(revision) = reader.take_source_revision() {
            let _ = codex_protocol::timing::observations::enqueue_runtime("reload_rollout_observed",
                &thread_id.map(|id| id.to_string()).unwrap_or_default(), "", "source_reconstruction",
                serde_json::json!({"store_id":crate::diagnostic_revision::store_id(path),
                    "revision":revision.value(), "parse_errors":decoder.parse_errors,
                    "replay_body_policy": if exclude_context_replay { "excluded" }
                        else if enroll_dependencies { "reference_size_only" } else { "verified_on_hydration" },
                    "unresolved_payloads":unresolved_payloads,
                    "atomic_snapshot":false,
                    "scope":"exact_index_record_stream_read; concurrent_append_may_extend_source"}));
            if let Some(timing) = timing {
                timing.source_revision = Some(revision);
            }
        }
        Ok((
            thread_id,
            Integrity { parse_errors: decoder.parse_errors, unresolved_payloads, first_gap },
            reader.take_payload_versions(),
        ))
    }
}

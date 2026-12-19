use std::io::Error as IoError;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use codex_protocol::ThreadId;
use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::ResumedHistory;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tracing::info;
use tracing::trace;
use tracing::warn;

use crate::compression;
use crate::payload_artifact::time_append_stage;

use super::AppendWriterTiming;
use super::RECONSTRUCTION_NOTICE_ID_BASE;
use super::RolloutRecorder;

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

    /// Load canonical history and dependency versions observed before hydration,
    /// without a separate discovery/decompression pass.
    pub async fn load_rollout_items_with_payload_versions(
        path: &Path,
    ) -> std::io::Result<(
        Vec<RolloutItem>,
        Option<ThreadId>,
        usize,
        Vec<crate::PayloadDependencyVersion>,
    )> {
        let (items, thread_id, errors, versions, _) =
            Self::load_rollout_items_inner(path, true, false).await?;
        Ok((items, thread_id, errors, versions))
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
        let (thread_id, parse_errors, trailing_partial_records, unresolved_payloads, versions) =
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
        tracing::debug!(target: super::LOG_TARGET,
            "Resumed rollout with {} items, thread ID: {:?}, parse errors: {}",
            items.len(),
            thread_id,
            parse_errors,
        );
        Self::append_reconstruction_notice(
            &mut items,
            parse_errors,
            trailing_partial_records,
            unresolved_payloads,
        );
        Ok((items, thread_id, parse_errors, versions, origins))
    }

    pub(super) fn append_reconstruction_notice(
        items: &mut Vec<RolloutItem>,
        parse_errors: usize,
        trailing_partial_records: usize,
        unresolved_payloads: usize,
    ) {
        if parse_errors > 0 {
            // A reference whose payload body is unreadable keeps its slot as a parse
            // error, but restoring that body restores the record: it is not malformed.
            let malformed_records = parse_errors
                .saturating_sub(trailing_partial_records)
                .saturating_sub(unresolved_payloads);
            let (skipped, payload_integrity, payload_guidance) = if unresolved_payloads == 0 {
                ("malformed", String::new(), "")
            } else {
                (
                    "unreadable",
                    format!(", unresolved_payload_artifacts={unresolved_payloads}"),
                    " Unresolved payload artifacts are record bodies under rollout-payloads/ that are missing or failed verification; restoring those exact files restores the records.",
                )
            };
            items.push(RolloutItem::ResponseItem(
                codex_protocol::models::ResponseItem::Message {
                    id: Some(codex_protocol::ResponseItemId::new(RECONSTRUCTION_NOTICE_ID_BASE)),
                    role: "developer".to_string(),
                    content: vec![codex_protocol::models::ContentItem::InputText {
                        text: format!(
                            "<rollout_reconstruction_gap>\nHistory is incomplete: {parse_errors} {skipped} rollout records were skipped. Integrity: malformed_records={malformed_records}, trailing_partial_records={trailing_partial_records}{payload_integrity}, complete=false.{payload_guidance} A trailing partial record indicates an interrupted append; other gaps may omit interior tool results or rollback markers. Missing records may include user constraints, context, rollback markers, or tool results. Do not treat this reconstruction as complete evidence or assume external effects were undone; reconcile affected work before relying on it.\n</rollout_reconstruction_gap>"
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
        let (_, errors, _, _, dependencies) = Self::for_each_rollout_item_with_versions_inner(
            path, false, capture_dependencies, true,
            |item, _| {
                if !matches!(item, RolloutItem::ContextReplay { .. }) {
                    visit(index, item);
                    index += 1;
                }
            },
        ).await?;
        Ok((errors, dependencies))
    }

    /// Visit each decoded rollout item without retaining the full rollout in memory.
    pub async fn for_each_rollout_item<F>(
        path: &Path,
        mut visit: F,
    ) -> std::io::Result<(Option<ThreadId>, usize)>
    where
        F: FnMut(RolloutItem),
    {
        Self::for_each_rollout_item_with_record_number(path, |item, _record_number| visit(item))
            .await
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
        let (thread_id, errors, _, _, _) = Self::try_visit_rollout_with_origins(
            path, false, false, true, false, None, |item, _, _| visit(item),
        ).await?;
        Ok((thread_id, errors))
    }

    /// Visit each valid rollout item together with its one-based non-empty record number.
    pub(crate) async fn for_each_rollout_item_with_record_number<F>(
        path: &Path,
        visit: F,
    ) -> std::io::Result<(Option<ThreadId>, usize)>
    where
        F: FnMut(RolloutItem, usize),
    {
        let (thread_id, errors, _, _) =
            Self::for_each_rollout_item_with_integrity(path, false, visit).await?;
        Ok((thread_id, errors))
    }

    pub(crate) async fn for_each_rollout_item_with_integrity<F>(
        path: &Path,
        enroll_dependencies: bool,
        visit: F,
    ) -> std::io::Result<(Option<ThreadId>, usize, usize, usize)>
    where
        F: FnMut(RolloutItem, usize),
    {
        let (id, errors, partial, unresolved, _) =
            Self::for_each_rollout_item_with_versions(path, enroll_dependencies, false, visit).await?;
        Ok((id, errors, partial, unresolved))
    }

    pub(crate) async fn for_each_rollout_item_with_versions<F>(
        path: &Path,
        enroll_dependencies: bool,
        capture_payload_versions: bool,
        visit: F,
    ) -> std::io::Result<(
        Option<ThreadId>, usize, usize, usize, Vec<crate::PayloadDependencyVersion>,
    )>
    where
        F: FnMut(RolloutItem, usize),
    {
        Self::for_each_rollout_item_with_versions_inner(
            path, enroll_dependencies, capture_payload_versions, false, visit,
        ).await
    }

    pub(crate) async fn for_each_rollout_item_with_versions_inner<F>(
        path: &Path,
        enroll_dependencies: bool,
        capture_payload_versions: bool,
        exclude_context_replay: bool,
        mut visit: F,
    ) -> std::io::Result<(
        Option<ThreadId>,
        usize,
        usize,
        usize,
        Vec<crate::PayloadDependencyVersion>,
    )>
    where
        F: FnMut(RolloutItem, usize),
    {
        Self::visit_rollout_with_origins(
            path, enroll_dependencies, capture_payload_versions, exclude_context_replay, false,
            None, |item, record, _| visit(item, record),
        ).await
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
        usize,
        usize,
        usize,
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

    /// V1 pair witness for new checkpoints. Legacy records may be standalone.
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
        usize,
        usize,
        usize,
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
        if codex_protocol::timing::observations::prepare_runtime_async_lane() {
            reader.capture_source_revision(false);
        }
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
        let invalid_pair = || IoError::new(ErrorKind::InvalidData,
            "incomplete or inconsistent compaction checkpoint/context pair; cannot resume");
        while let Some(record) = reader
            .next_record(enroll_dependencies, timing.as_mut().map(|t| &mut t.payload))
            .await?
        {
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
            let terminated = reader.last_line_terminated();
            let decoded = if let HydratedRecord::Text(line) = &record
                && line.len() < BLOCKING_DECODE_THRESHOLD_BYTES
            {
                time_append_stage(timing.as_mut().map(|t| &mut t.decode), || {
                    decoder.decode(line, terminated)
                })
            } else {
                let (returned_decoder, result, measured) = tokio::task::spawn_blocking(move || {
                    let mut decoder = decoder;
                    let mut measured = measure_decode.then(<(Duration, Duration)>::default);
                    let result = match record {
                        HydratedRecord::Text(line) => {
                            time_append_stage(measured.as_mut().map(|t| &mut t.0), || {
                                decoder.decode(&line, terminated)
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
            if let Some(item) = decoded? {
                if let Some((prior, position, origin)) = checkpoint.take() {
                    let RolloutItem::Compacted(compacted) = &prior else {
                        return Err(invalid_pair());
                    };
                    let provenance = compacted.provenance.as_ref().ok_or_else(invalid_pair)?;
                    let witness = &provenance.operation.request["checkpoint_pair"];
                    let version = witness["expected_source_history_version"].as_u64().ok_or_else(invalid_pair)?;
                    if position + 1 != decoder.record_number || !terminated
                        || compacted.window_id.as_ref() != Some(&provenance.operation_id)
                        || !matches!(&item, RolloutItem::AdditionalContextState { version: 1, turn_id, .. }
                            if turn_id == &provenance.turn_id)
                        || Self::checkpoint_pair(&provenance.operation_id, version, &item)? != *witness
                    {
                        return Err(invalid_pair());
                    }
                    visit(prior, position, origin).await?;
                }
                if matches!(&item, RolloutItem::Compacted(compacted)
                    if compacted.provenance.as_ref().is_some_and(|p|
                        p.operation.request.get("checkpoint_pair").is_some()))
                {
                    checkpoint = Some((item, decoder.record_number, decoder.diagnostic_origin.take()));
                    continue;
                }
                visit(item, decoder.record_number, decoder.diagnostic_origin.take()).await?;
            }
        }
        if checkpoint.is_some() {
            return Err(invalid_pair());
        }
        let thread_id = decoder.finish(path)?;
        if let Some(revision) = reader.take_source_revision() {
            let _ = codex_protocol::timing::observations::enqueue_runtime("reload_rollout_observed",
                &thread_id.map(|id| id.to_string()).unwrap_or_default(), "", "source_reconstruction",
                serde_json::json!({"store_id":crate::diagnostic_revision::store_id(path),
                    "revision":revision.value(), "parse_errors":decoder.parse_errors,
                    "replay_body_policy": if exclude_context_replay { "excluded" }
                        else if enroll_dependencies { "reference_size_only" } else { "verified_on_hydration" },
                    "partial_tail":decoder.last_record_partial,
                    "unresolved_payloads":reader.unresolved_payloads(),
                    "atomic_snapshot":false,
                    "scope":"exact_index_record_stream_read; concurrent_append_may_extend_source"}));
            if let Some(timing) = timing {
                timing.source_revision = Some(revision);
            }
        }
        Ok((
            thread_id,
            decoder.parse_errors,
            usize::from(decoder.last_record_partial),
            reader.unresolved_payloads(),
            reader.take_payload_versions(),
        ))
    }

    pub async fn get_rollout_history(path: &Path) -> std::io::Result<InitialHistory> {
        let (items, thread_id, parse_errors, _, diagnostic_origins) =
            Self::load_rollout_items_with_origins(path, false).await?;
        if parse_errors > 0 {
            warn!(target: super::LOG_TARGET,
                ?path,
                parse_errors, "rollout history is incomplete: malformed records were skipped"
            );
        }
        let conversation_id = thread_id
            .ok_or_else(|| IoError::other("failed to parse thread ID from rollout file"))?;

        if items.is_empty() {
            return Ok(InitialHistory::New);
        }

        info!(target: super::LOG_TARGET, "Resumed rollout successfully from {path:?}");
        Ok(InitialHistory::Resumed(ResumedHistory {
            conversation_id,
            history: Arc::new(items),
            rollout_path: Some(compression::plain_rollout_path(path)),
            diagnostic_origins,
        }))
    }
}

/// Decode current rollout JSONL records with a stable record ordinal and thread identity.
#[derive(Default)]
pub(crate) struct RolloutRecordDecoder {
    thread_id: Option<ThreadId>,
    parse_errors: usize,
    last_record_partial: bool,
    saw_non_empty_line: bool,
    record_number: usize,
    capture_origins: bool,
    diagnostic_origin: Option<DiagnosticOrigin>,
}

fn discard_verified_replay_capture(value: &mut Value) {
    if value["format_version"].as_u64()
        != Some(u64::from(CURRENT_ROLLOUT_FORMAT_VERSION))
        || value["type"].as_str() != Some("context_replay")
    {
        return;
    }
    let Some(payload) = value["payload"].as_object_mut() else {
        return;
    };
    if payload.len() != 5
        || !["version", "turn_id", "sampling_request_id", "physical_attempt_id"]
            .iter()
            .all(|key| payload.contains_key(*key))
    {
        return;
    }
    let Some(capture) = payload.get_mut("capture") else {
        return;
    };
    // The artifact reader has verified length/hash/type and fully parsed the
    // capture as Value, the exact unconstrained type of this field. Avoid
    // rematerializing that discarded tree through RolloutLine and the tagged
    // enum. The canonical decoder still validates the whole current envelope.
    // Reserved serde_json map keys can change meaning during re-deserialization;
    // leave those and unusual numeric representations on the original path.
    if is_plain_replay_json(capture) {
        *capture = Value::Null;
    }
}

fn is_plain_replay_json(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().all(|(key, child)| {
            !key.starts_with("$serde_json::private::") && is_plain_replay_json(child)
        }),
        Value::Array(items) => items.iter().all(is_plain_replay_json),
        Value::Number(number) => number.is_i64() || number.is_u64() || number.as_f64().is_some(),
        _ => true,
    }
}

impl RolloutRecordDecoder {
    fn begin_record(&mut self) {
        self.saw_non_empty_line = true;
        self.last_record_partial = false;
        self.record_number = self.record_number.saturating_add(1);
    }

    /// A record the caller classified as irrelevant still occupies its record slot.
    pub(crate) fn note_undecoded_record(&mut self) {
        self.begin_record();
    }

    /// A referenced body the caller could not read counts as a malformed record.
    pub(crate) fn note_unreadable_record(&mut self) {
        self.begin_record();
        self.parse_errors = self.parse_errors.saturating_add(1);
    }

    pub(crate) fn parse_errors(&self) -> usize {
        self.parse_errors
    }

    pub(crate) fn decode(
        &mut self,
        line: &str,
        terminated: bool,
    ) -> std::io::Result<Option<RolloutItem>> {
        self.begin_record();
        let v: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                warn!(target: super::LOG_TARGET,
                    record = self.record_number,
                    bytes = line.len(),
                    "failed to parse rollout record as JSON: {e}"
                );
                self.parse_errors = self.parse_errors.saturating_add(1);
                self.last_record_partial = !terminated && e.is_eof();
                return Ok(None);
            }
        };
        self.decode_value(v)
    }

    fn decode_value(&mut self, mut v: Value) -> std::io::Result<Option<RolloutItem>> {
        let record_number = self.record_number;
        if let Some(fields) = v.as_object() {
            crate::wire::validate_rollout_version(fields.get("format_version"), record_number)?;
        }
        // Secondary session metadata is provenance for a fork source, not
        // the canonical thread's schema/operational history. Preserve the
        // existing recoverable-gap treatment for that optional provenance.
        let secondary_metadata =
            self.thread_id.is_some() && v.get("type").and_then(Value::as_str) == Some("session_meta");
        // Malformed optional provenance isn't a history gap.
        let origin = if self.capture_origins {
            v.as_object_mut().and_then(|fields| fields.remove("diagnostic_origin"))
        } else {
            None
        };
        let record_type = v.get("type").and_then(Value::as_str);
        let compacted = record_type == Some("compacted");
        // Skipping incompatible settings can replay historical developer context
        // under different semantics. Preserve the file, but refuse the resume.
        let settings_record = record_type == Some("turn_context")
            || (record_type == Some("event_msg")
                && v.pointer("/payload/type").and_then(Value::as_str)
                    == Some("thread_settings_applied"));
        match RolloutLine::from_json_value(v) {
            Ok(rollout_line) => {
                let item = rollout_line.item;
                // Use the FIRST SessionMeta encountered in the file as the canonical
                // thread id and main session information. Keep all items intact.
                if self.thread_id.is_none()
                    && let RolloutItem::SessionMeta(session_meta_line) = &item
                {
                    self.thread_id = Some(session_meta_line.meta.id);
                }
                if item.is_origin_diagnostic() {
                    self.diagnostic_origin = origin
                        .and_then(|value| serde_json::from_value::<DiagnosticOrigin>(value).ok())
                        .filter(|origin| !origin.id.is_nil());
                }
                Ok(Some(item))
            }
            Err(e) => {
                // A checkpoint replaces the entire model history. Skipping a malformed or
                // unsupported checkpoint would reconstruct a different conversation.
                if compacted {
                    return Err(IoError::new(
                        ErrorKind::InvalidData,
                        format!("invalid compaction checkpoint at rollout record {record_number}: {e}"),
                    ));
                }
                if settings_record {
                    return Err(IoError::new(
                        ErrorKind::InvalidData,
                        format!("invalid settings at rollout record {record_number}: {e}"),
                    ));
                }
                // Match the Serde diagnostic itself, not quoted record data inside it.
                if !secondary_metadata && e.to_string().starts_with("unknown variant `") {
                    return Err(IoError::new(
                        ErrorKind::Unsupported,
                        format!("unsupported rollout representation at record {record_number}: {e}"),
                    ));
                }
                trace!(target: super::LOG_TARGET, "failed to parse rollout line: {e}");
                self.parse_errors = self.parse_errors.saturating_add(1);
                Ok(None)
            }
        }
    }

    pub(crate) fn finish(&self, path: &Path) -> std::io::Result<Option<ThreadId>> {
        if !self.saw_non_empty_line {
            return Err(IoError::new(ErrorKind::InvalidData, "empty session file"));
        }

        // A damaged metadata payload must not hide an otherwise usable rollout.
        Ok(self.thread_id.or_else(|| {
            let (_, id) =
                crate::list::parse_timestamp_uuid_from_filename(path.file_name()?.to_str()?)?;
            ThreadId::from_string(&id.to_string()).ok()
        }))
    }
}

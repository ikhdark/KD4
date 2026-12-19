use std::collections::BTreeMap;

use codex_protocol::protocol::TurnTimingRequestDiagnosticsStatus;
use codex_protocol::protocol::TurnTimingRequestTokenCategories;
use sha2::Digest;
use sha2::Sha256;

use super::{ArchiveEvent, ArchiveProducer, TurnTimingState, TurnTimingStateInner, u128_to_u64_ms};

/// One bounded optional diagnostic baseline, never an authority/cache receipt.
pub(super) struct CanonicalInputSection {
    attempt_id: String,
    raw_items: Vec<Vec<u8>>,
    before_close: Sha256,
    retained_tool_output_count: usize,
    tool_output_count: usize,
}

impl CanonicalInputSection {
    fn hash(
        cache: &mut Option<Self>,
        raw: &[u8],
        items: &[&[u8]],
        attempt_id: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Option<(String, serde_json::Value)> {
        let previous = cache.as_ref();
        let shared = previous.map_or(0, |previous| previous.raw_items.iter().zip(items)
            .take_while(|(a, b)| !cancelled() && a.as_slice() == **b).count());
        if cancelled() { return None; }
        let prior = previous.filter(|previous| shared == previous.raw_items.len());
        let start = prior.map_or(0, |previous| previous.raw_items.len());
        let mut tool_outputs = Vec::new();
        let mut retained_tool_output_count = prior.map_or(0, |prior| prior.retained_tool_output_count);
        let mut tool_output_count = prior.map_or(0, |previous| previous.tool_output_count);
        let mut hasher = prior.map_or_else(|| {
            let mut hasher = Sha256::new(); hasher.update(b"["); hasher
        }, |previous| previous.before_close.clone());
        let mut prefix = hasher.clone();
        for (index, item) in items.iter().enumerate().skip(start) {
            if cancelled() { return None; }
            if index != 0 { hasher.update(b","); }
            let value: serde_json::Value = serde_json::from_slice(item).ok()?;
            if matches!(value["type"].as_str(), Some("function_call_output" | "custom_tool_call_output")) {
                tool_output_count = tool_output_count.saturating_add(1);
                if retained_tool_output_count < 1024 {
                    retained_tool_output_count += 1;
                    let text = value["output"].as_str();
                    tool_outputs.push(serde_json::json!({
                        "item_index":index, "call_id":value["call_id"],
                        "output_sha256":text.map(|text| hex::encode(Sha256::digest(text.as_bytes()))),
                        "text_bytes":text.map(str::len),
                    }));
                }
            }
            hasher.update(value.to_string().as_bytes());
            if index + 1 == shared { prefix = hasher.clone(); }
        }
        let mut finished = hasher.clone(); finished.update(b"]");
        prefix.update(b"]");
        let hash = hex::encode(finished.finalize());
        // Persist only new output identities on an append. The existing
        // predecessor/prefix receipt recovers unchanged identities without
        // copying an ever-growing inventory into every timing observation.
        let evidence = serde_json::json!({
            "attempt_id":attempt_id, "previous_attempt_id":previous.map(|previous| &previous.attempt_id),
            "input_items":items.len(), "previous_input_items":previous.map(|previous| previous.raw_items.len()),
            "shared_prefix_items":previous.map(|_| shared),
            "shared_prefix_sha256":previous.map(|_| hex::encode(prefix.finalize())),
            "input_sha256":hash, "basis":"canonical_json_transport_input_v1",
            "tool_outputs":{"complete":tool_output_count == retained_tool_output_count,
                "actual_count":tool_output_count, "rows":tool_outputs,
                "inherited_from_attempt_id":prior.map(|previous| &previous.attempt_id),
                "inherited_prefix_items":start,
                "scope":"transport input only; absence does not prove absence from provider-held logical history"},
        });
        if cancelled() { return None; }
        // Both retained payload and per-item overhead are bounded. A replacement,
        // unknown encoding, or oversized baseline takes the exact cold path.
        if raw.len() <= 8 * 1024 * 1024 && items.len() <= 16_384 {
            let mut raw_items = cache.take().map_or_else(Vec::new, |prior| prior.raw_items);
            raw_items.truncate(shared);
            raw_items.extend(items[shared..].iter().map(|item| item.to_vec()));
            *cache = Some(Self {
                attempt_id: attempt_id.to_owned(), raw_items, before_close: hasher,
                retained_tool_output_count, tool_output_count,
            });
        } else { *cache = None; }
        Some((hash, evidence))
    }
}

impl TurnTimingState {
    /// Capture the dispatched bytes independently of optional post-dispatch
    /// token accounting, so cancelled/failed attempts still have an identity.
    pub fn record_model_request_payload(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        bytes: &[u8],
    ) {
        self.record_model_request_payload_digest(
            sampling_request_id, physical_attempt_id, hex::encode(Sha256::digest(bytes)), bytes.len(),
        );
    }

    pub fn record_model_request_payload_digest(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        hash: String,
        byte_count: usize,
    ) {
        if self.runtime_async_observations_enabled() {
            self.observe_runtime_queued(
                "model_request_identity",
                physical_attempt_id,
                serde_json::json!({
                    "sampling_request_id": sampling_request_id,
                    "physical_attempt_id": physical_attempt_id,
                    "wire_sha256": hash,
                    "bytes": byte_count,
                    "basis": "exact_dispatched_bytes",
                }),
            );
        }
        let mut state = self.state();
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request
                    .physical_attempt_ids
                    .iter()
                    .any(|id| id == physical_attempt_id)
        }) {
            request
                .request_sha256_by_attempt
                .insert(physical_attempt_id.to_owned(), hash);
            state.refresh_completed_request_diagnostics(sampling_request_id);
        }
    }

    /// Optional canonical section hashes belong to the existing blocking
    /// diagnostics worker, not the dispatch callback. Keep the wire-byte hash
    /// above available even when that worker is cancelled or fails.
    pub fn record_model_request_sections(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        fields: &BTreeMap<&str, &serde_json::value::RawValue>,
        input_items: Option<&[&serde_json::value::RawValue]>,
        cancelled: &impl Fn() -> bool,
    ) {
        let fields = fields.iter().map(|(&key, value)| (key, value.get().as_bytes())).collect();
        let input_items = input_items.map(|items| items.iter().map(|value| value.get().as_bytes()).collect::<Vec<_>>());
        self.record_model_request_section_slices(
            sampling_request_id, physical_attempt_id, &fields, input_items.as_deref(), cancelled,
        );
    }

    pub fn record_model_request_section_slices(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        fields: &BTreeMap<&str, &[u8]>,
        input_items: Option<&[&[u8]]>,
        cancelled: &impl Fn() -> bool,
    ) {
        let canonical = |value: &[u8]| {
            serde_json::from_slice::<serde_json::Value>(value).ok()
                .map(|value| hex::encode(Sha256::digest(value.to_string().as_bytes())))
        };
        let mut sections = BTreeMap::new();
        for (&key, &value) in fields {
            if cancelled() { return; }
            if key != "input" && let Some(digest) = canonical(value) {
                sections.insert(key.to_owned(), digest);
            }
        }
        if cancelled() { return; }
        // Hash input last. Once a predecessor is installed, publish the
        // corresponding receipt even if cancellation arrives during handoff.
        let mut prefix_evidence = None;
        let mut committed_baseline = None;
        if let Some(&value) = fields.get("input") {
            if let Some(items) = input_items {
                let mut baseline = self.canonical_input_section.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((digest, receipt)) = CanonicalInputSection::hash(
                    &mut baseline, value, items, physical_attempt_id, cancelled,
                ) {
                    // No later attempt can inherit this baseline before its
                    // receipt is published. This is the only cache-lock owner.
                    committed_baseline = Some(baseline);
                    prefix_evidence = Some(receipt);
                    sections.insert("input".to_owned(), digest);
                }
            }
            if prefix_evidence.is_none() && !cancelled() && let Some(digest) = canonical(value) {
                sections.insert("input".to_owned(), digest);
            }
        }
        if prefix_evidence.is_none() && cancelled() { return; }
        let mut state = self.state();
        if let Some(evidence) = prefix_evidence {
            if let Some(snapshot) = state.completed_snapshot.as_mut() {
                snapshot.profile.measurements.input_prefix(physical_attempt_id, evidence.clone());
            }
            state.measurements.input_prefix(physical_attempt_id, evidence);
        }
        drop(committed_baseline);
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request
                    .physical_attempt_ids
                    .iter()
                    .any(|id| id == physical_attempt_id)
        }) {
            request
                .request_section_sha256_by_attempt
                .insert(physical_attempt_id.to_owned(), sections);
        }
        state.refresh_completed_request_diagnostics(sampling_request_id);
    }

    pub fn record_model_response_id(&self, attempt_id: &str, response_id: &str) {
        let mut state = self.state();
        let request_id = state.model_requests.iter_mut().rev().find(|request| {
            request.physical_attempt_ids.iter().any(|id| id == attempt_id)
        }).and_then(|request| {
            request.response_id_by_attempt.insert(attempt_id.to_owned(), response_id.to_owned());
            request.sampling_request_id.clone()
        });
        if let Some(request_id) = request_id {
            state.refresh_completed_request_diagnostics(&request_id);
        } else if state.model_request_history_truncated {
            self.model_usage_receipts.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .acknowledge_evicted_attempt(attempt_id);
        }
    }

    pub fn record_model_request_diagnostics_unavailable(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
    ) {
        let mut state = self.state();
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request.diagnostics_owner_attempt_id.as_deref()
                    == Some(physical_attempt_id)
        }) {
            request.request_diagnostics_status = TurnTimingRequestDiagnosticsStatus::Unavailable;
        }
        let late = state.completed_snapshot.is_some();
        state.refresh_completed_request_diagnostics(sampling_request_id);
        drop(state);
        if late {
            tracing::info!(target: "codex_core::turn_timing",
                sampling_request_id,
                physical_attempt_id,
                request_diagnostics_status = "unavailable",
                "late model request diagnostics"
            );
        }
    }

    pub const MAX_MODEL_STREAM_DELIVERY_BYTES: usize = 16 * 1024;

    pub fn record_model_stream_delivery(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        summary: &str,
        first_token_process_us: Option<u64>,
    ) {
        // Diagnostics can arrive after the canonical request/attempt tail
        // evicted their row. Keep that observation in the model journal; it
        // must not bind to the current generation or update an unrelated row.
        let summary = (summary.len() <= Self::MAX_MODEL_STREAM_DELIVERY_BYTES).then_some(summary);
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let mut retained = false;
        if let Some(summary) = summary
            && let Some(request) = state.model_requests.iter_mut().find(|request| {
                request.sampling_request_id.as_deref() == Some(sampling_request_id)
                    && request.physical_attempt_ids.iter().any(|id| id == physical_attempt_id)
            })
        {
            request.stream_delivery_by_attempt.insert(physical_attempt_id.to_owned(), summary.to_owned());
            retained = true;
            state.refresh_completed_request_diagnostics(sampling_request_id);
        }
        // Bound first token against its own physical measurement row, not the
        // independently retained canonical request tail.
        let first_token_elapsed_ns = if self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id()) {
            first_token_process_us.and_then(|us| state.event_offset_ns(u128::from(us) * 1_000))
        } else {
            None
        };
        if let Some(elapsed_ns) = first_token_elapsed_ns {
            state.measurements.first_token(sampling_request_id, physical_attempt_id, elapsed_ns);
            if let Some(snapshot) = state.completed_snapshot.as_mut() {
                snapshot.profile.measurements.first_token(sampling_request_id, physical_attempt_id, elapsed_ns);
            }
        }
        let spill_first_token = first_token_elapsed_ns.is_some()
            && state.measurements.attempt_may_have_spilled(physical_attempt_id);
        let spill_summary = !retained && summary.is_some() && state.model_request_history_truncated;
        if spill_summary || spill_first_token {
            state.archive_model_record(&mut archive, || ArchiveEvent::ModelAttemptStream {
                sampling_request_id: sampling_request_id.to_owned(),
                physical_attempt_id: physical_attempt_id.to_owned(),
                first_token_ms: first_token_elapsed_ns.map(u128_to_u64_ms),
                stream_delivery: summary.filter(|_| spill_summary).map(str::to_owned),
            });
        }
    }

    pub fn record_response_queue_timing(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        stage: &'static str,
        observation: codex_protocol::timing::ResponseQueueTiming,
    ) {
        if !matches!(stage, "api_to_mapper" | "mapper_to_turn") {
            return;
        }
        let mut state = self.state();
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request
                    .physical_attempt_ids
                    .iter()
                    .any(|id| id == physical_attempt_id)
        }) {
            request
                .response_queue_timing_by_attempt
                .entry(physical_attempt_id.to_string())
                .or_default()
                .insert(stage.to_string(), observation.clone());
        }
        let late = state.completed_snapshot.is_some();
        state.refresh_completed_request_diagnostics(sampling_request_id);
        drop(state);
        if late {
            tracing::info!(target: "codex_core::turn_timing", { event.name = "codex.response_queue_timing",
                sampling_request_id, physical_attempt_id, stage,
                timing_json = %serde_json::to_string(&observation).unwrap_or_default() },
                "late response queue timing");
        }
    }

    pub fn record_model_request_token_categories(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        categories: TurnTimingRequestTokenCategories,
    ) {
        let mut state = self.state();
        let late_categories = state.completed_snapshot.is_some()
            .then(|| categories.clone());
        if let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request.diagnostics_owner_attempt_id.as_deref()
                    == Some(physical_attempt_id)
        }) {
            request.request_token_categories = Some(categories);
            if request.fixed_prefix_reuse_eligible.is_some() {
                request.request_diagnostics_status = TurnTimingRequestDiagnosticsStatus::Complete;
            }
        }
        state.refresh_completed_request_diagnostics(sampling_request_id);
        drop(state);
        if let Some(categories) = late_categories {
            tracing::info!(target: "codex_core::turn_timing", sampling_request_id, physical_attempt_id,
                request_token_categories = ?categories,
                "late model request token categories");
        }
    }

    /// Records cache-reuse identity on the logical request once. HTTP retries
    /// share that request row, so a later physical attempt must not overwrite
    /// the eligibility observed for the original dispatch. The cache key is
    /// persisted only as a stable SHA-256 fingerprint because callers may
    /// supply an override containing private session metadata.
    pub fn record_model_request_cache_identity(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        fixed_prefix_reuse_eligible: bool,
        prompt_cache_key: Option<&str>,
    ) {
        let mut state = self.state();
        let Some(request) = state.model_requests.iter_mut().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request.diagnostics_owner_attempt_id.as_deref()
                    == Some(physical_attempt_id)
        }) else {
            return;
        };
        if request.fixed_prefix_reuse_eligible.is_some() {
            return;
        }
        request.fixed_prefix_reuse_eligible = Some(fixed_prefix_reuse_eligible);
        if request.request_token_categories.is_some() {
            request.request_diagnostics_status = TurnTimingRequestDiagnosticsStatus::Complete;
        }
        request.prompt_cache_key_fingerprint =
            prompt_cache_key.map(|key| hex::encode(Sha256::digest(key.as_bytes())));
        let late_request = state.completed_snapshot.as_ref().and_then(|_| {
            state.model_requests.iter()
                .find(|request| request.sampling_request_id.as_deref() == Some(sampling_request_id))
                .map(|request| (
                    request.request_diagnostics_status,
                    request.prompt_cache_key_fingerprint.clone(),
                ))
        });
        state.refresh_completed_request_diagnostics(sampling_request_id);
        drop(state);
        if let Some((status, cache_fingerprint)) = late_request {
            tracing::info!(target: "codex_core::turn_timing",
                sampling_request_id,
                physical_attempt_id,
                request_diagnostics_status = ?status,
                fixed_prefix_reuse_eligible,
                prompt_cache_key_fingerprint = ?cache_fingerprint,
                "late model request cache identity"
            );
        }
    }
}

impl TurnTimingStateInner {
    pub(super) fn refresh_completed_request_diagnostics(&mut self, sampling_request_id: &str) {
        let Some(snapshot) = self.completed_snapshot.as_mut() else {
            return;
        };
        let Some(current) = self.model_requests.iter()
            .find(|request| request.sampling_request_id.as_deref() == Some(sampling_request_id))
        else {
            return;
        };
        if let Some(request) = snapshot.profile.model_requests.iter_mut().find(|request| {
            request.sampling_request_id == current.sampling_request_id
                && request.physical_attempt_ids == current.physical_attempt_ids
        }) {
            request.logical_context_sha256 = current.logical_context_sha256.clone();
            request.request_sha256_by_attempt = current.request_sha256_by_attempt.clone();
            request.request_section_sha256_by_attempt = current.request_section_sha256_by_attempt.clone();
            request.response_id_by_attempt = current.response_id_by_attempt.clone();
            request.request_token_categories = current.request_token_categories.clone();
            request.request_diagnostics_status = current.request_diagnostics_status;
            request.response_queue_timing_by_attempt = current.response_queue_timing_by_attempt.clone();
            request.stream_delivery_by_attempt = current.stream_delivery_by_attempt.clone();
            request.fixed_prefix_reuse_eligible = current.fixed_prefix_reuse_eligible;
            request.prompt_cache_key_fingerprint = current.prompt_cache_key_fingerprint.clone();
        }
    }
}

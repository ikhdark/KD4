//! Shared checkpoint eligibility, failure resolution and exact replacement pricing.

mod pressure_retirement;
pub use pressure_retirement::PressureRetirementReason;
pub(super) mod projection;

use std::collections::BTreeMap;
use std::sync::Arc;

use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;

use super::ToolHistoryCandidate;
use super::ToolHistoryState;
use super::is_sha256_hex;
use super::sha256;

const MINIMUM_RAW_TOKENS: u64 = 256;
const MINIMUM_SAVED_TOKENS: u64 = 64;
const MINIMUM_RELATIVE_SAVINGS_PERCENT: u64 = 25;

/// S16/AT03: only arguments larger than this are evicted with their retired output.
const ARGUMENT_STUB_MIN_BYTES: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum NestedReadCoverage {
    IdentityOnly,
    FullFile,
    SelectionOnly,
    IncompleteOrUnknown,
}

#[derive(Default)]
pub(super) struct FailureResolutionIndex<'a> {
    successes: std::cell::OnceCell<LatestSuccessIndex<'a>>,
}

#[derive(Default)]
struct LatestSuccessIndex<'a> {
    turn_rank: BTreeMap<&'a str, usize>,
    by_turn: BTreeMap<(&'a str, &'a str, &'a str), &'a ToolHistoryCandidate>,
    authorized: BTreeMap<(&'a str, &'a str), (usize, &'a ToolHistoryCandidate)>,
}

#[derive(Clone, Debug)]
struct CheckpointPin {
    text: String,
    estimated_tokens: usize,
    model_tokens: usize,
}

fn qualify_stale_pin(text: &str) -> Option<String> {
    let mut pin = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let fields = pin.as_object_mut()?;
    if fields.get("source_dependencies_current") == Some(&serde_json::Value::Bool(false)) {
        return None;
    }
    fields.insert("source_dependencies_current".into(), false.into());
    serde_json::to_string(&pin).ok()
}

impl CheckpointPin {
    fn new(text: String) -> Self {
        Self {
            estimated_tokens: approx_token_count(&text),
            model_tokens: codex_utils_output_truncation::model_token_count(&text),
            text,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CheckpointPins {
    original_model_tokens: usize,
    base: CheckpointPin,
    enriched: Option<CheckpointPin>,
    qualified: Option<CheckpointPin>,
    stale_qualified: Option<CheckpointPin>,
    stale_base: CheckpointPin,
    stale_enriched: Option<CheckpointPin>,
}

struct CheckpointArgument<'a> {
    index: usize,
    original: &'a str,
    sha256: String,
    stub: String,
    original_tokens: usize,
    stub_tokens: usize,
    estimated_savings: usize,
}

struct CheckpointRewrite<'a> {
    pin: &'a CheckpointPin,
    argument: Option<CheckpointArgument<'a>>,
    original_tokens: usize,
    replacement_tokens: usize,
    saved_tokens_estimate: u64,
}

impl CheckpointRewrite<'_> {
    fn evidence(&self) -> serde_json::Value {
        serde_json::json!({
            "original_tokens": self.original_tokens,
            "replacement_tokens": self.replacement_tokens,
            "saved_tokens_estimate": self.saved_tokens_estimate,
            "arguments": self.argument.as_ref().map(|argument| serde_json::json!({
                "original_sha256": argument.sha256,
                "original_bytes": argument.original.len(),
                "stub_sha256": sha256(argument.stub.as_bytes()),
                "stub_bytes": argument.stub.len(),
            })),
        })
    }
}

impl ToolHistoryCandidate {
    /// A checkpoint describes what survived, not whether the task no longer
    /// needs it. Keep producer assertions separate from runtime eligibility.
    fn checkpoint_preservation(&self, pin: &CheckpointPin) -> serde_json::Value {
        let pin_sha256 = sha256(pin.text.as_bytes());
        let pin = serde_json::from_str::<serde_json::Value>(&pin.text).ok();
        let output = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        let notes = ["decision", "conclusion", "qualifications", "uncertainty", "unresolved_dependencies"]
            .into_iter().filter_map(|key| {
                let value = output.as_ref()?.get(key)?;
                // Never truncate a qualification into an apparently complete
                // assertion. Large notes retain their exact artifact route.
                let inline = serde_json::to_vec(value).ok()?.len() <= 1024;
                Some(serde_json::json!({"field":key, "inline_complete":inline,
                    "value":inline.then_some(value)}))
            }).collect::<Vec<_>>();
        let not_recorded = serde_json::json!({"status":"not_recorded"});
        serde_json::json!({
            "pin":pin,
            "pin_sha256":pin_sha256,
            "producer_notes":notes,
            "producer_notes_scope":"quoted producer assertions; not verified conclusions or completion",
            "semantic_conclusion":not_recorded,
            "unresolved_task_dependencies":not_recorded,
            "qualifications":{
                "digest":"bounded producer excerpt, not a semantic summary",
                "source_dependencies_current":self.source_dependencies_current,
                "source_dependencies":self.source_dependencies,
                "consumption":"historical provider exposure, not review or future irrelevance",
            },
            "recovery":{"tool":"read_tool_output", "arguments":{
                "artifact_id":self.artifact_id,
                "selectors":[{"kind":"bytes", "start":0, "end":self.artifact_bytes}],
            }},
        })
    }
}

impl ToolHistoryState {
    /// A later, consumed success for exactly the same invocation resolves a
    /// failed observation. Never infer resolution from similar output or a
    /// checklist status, and revoke it when the replacement evidence is stale.
    pub(super) fn failure_resolution<'a>(
        &'a self,
        candidate: &ToolHistoryCandidate,
        index: &FailureResolutionIndex<'a>,
    ) -> Option<&'a ToolHistoryCandidate> {
        let identity = candidate.supersession_identity.as_deref()?;
        if candidate.successful || !action_bound_supersession_identity(identity) {
            return None;
        }
        let action = identity.rsplit_once(':')?.0;
        let consumed = candidate.consumed_by_generation.as_ref()?;
        let index = index.successes.get_or_init(|| {
            let mut index = LatestSuccessIndex::default();
            for (rank, turn) in self.consumption_turns.iter().enumerate() {
                index.turn_rank.entry(turn.as_str()).or_insert(rank);
            }
            for replacement in self.candidates.values() {
                if !replacement.successful || !replacement.complete || !replacement.projection_eligible
                    || self.artifact_pin_source_invalidated(replacement)
                {
                    continue;
                }
                let Some(later) = replacement.consumed_by_generation.as_ref() else { continue; };
                let Some(identity) = replacement.supersession_identity.as_deref()
                    .filter(|identity| action_bound_supersession_identity(identity)) else { continue; };
                let Some((action, _)) = identity.rsplit_once(':') else { continue; };
                let tool = replacement.tool_identity.as_str();
                index.by_turn.entry((tool, action, later.turn_id.as_str())).and_modify(|best| {
                    if best.consumed_by_generation.as_ref().is_some_and(|old| old.ordinal < later.ordinal) {
                        *best = replacement;
                    }
                }).or_insert(replacement);
                if identity.starts_with("authorized-v1:")
                    && let Some(&rank) = index.turn_rank.get(later.turn_id.as_str())
                {
                    index.authorized.entry((tool, action)).and_modify(|best| {
                        if best.0 < rank {
                            *best = (rank, replacement);
                        }
                    }).or_insert((rank, replacement));
                }
            }
            index
        });
        let tool = candidate.tool_identity.as_str();
        if let Some(&later) = index.by_turn.get(&(tool, action, consumed.turn_id.as_str()))
            && later.consumed_by_generation.as_ref().is_some_and(|later| later.ordinal > consumed.ordinal)
        {
            return Some(later);
        }
        if identity.starts_with("authorized-v1:")
            && let Some(&rank) = index.turn_rank.get(consumed.turn_id.as_str())
            && let Some(&(later_rank, replacement)) = index.authorized.get(&(tool, action))
            && later_rank > rank
        {
            return Some(replacement);
        }
        None
    }

    /// Prepare the final base and nested-read variants once. The nested data
    /// is derived only from the exact retained output, not observation state.
    fn checkpoint_pins<'a>(&self, candidate: &'a ToolHistoryCandidate) -> Option<&'a CheckpointPins> {
        if !candidate.artifact_pin_available() || candidate.consumed_by_generation.is_none() {
            return None;
        }
        candidate.derived.checkpoint_pin.get_or_init(|| {
            let mut pin = candidate.artifact_pin_value()?;
            let base = CheckpointPin::new(serde_json::to_string(&pin).ok()?);
            const MAX_NESTED_READS: usize = 4;
            let mut reads = Vec::new();
            let mut coverage = Vec::new();
            let mut omitted = 0usize;
            for result in self.code_mode_nested_evidence.get(&candidate.call_id)
                .into_iter().flat_map(|nested| nested.values())
            {
                let Ok(output) = serde_json::from_str::<serde_json::Value>(&result.output) else {
                    continue;
                };
                let (Some(path), Some(hash)) = (
                    output.get("path").and_then(serde_json::Value::as_str),
                    output.get("source_sha256").and_then(serde_json::Value::as_str),
                ) else {
                    continue;
                };
                if !is_sha256_hex(hash) {
                    continue;
                }
                if reads.len() == MAX_NESTED_READS {
                    omitted += 1;
                    continue;
                }
                let mut read = serde_json::json!({"path": path, "source_sha256": hash});
                if let Some(bytes) = output.get("canonical_bytes") {
                    read["canonical_bytes"] = bytes.clone();
                }
                // A matching source hash need not have delivered any content.
                // Describe this observation, not freshness or cumulative coverage.
                coverage.push(if output["unchanged"] == true
                    || output["selection_status"] == codex_tool_artifacts::source::UNCHANGED_SELECTION_STATUS
                {
                    NestedReadCoverage::IdentityOnly
                } else if output["file_complete"] == true && output["complete"] == true {
                    NestedReadCoverage::FullFile
                } else if output["file_complete"] == false && output["complete"] == true {
                    NestedReadCoverage::SelectionOnly
                } else {
                    NestedReadCoverage::IncompleteOrUnknown
                });
                reads.push(read);
            }
            pin["source_dependencies_current"] = false.into();
            let stale_base = CheckpointPin::new(serde_json::to_string(&pin).ok()?);
            if let Some(object) = pin.as_object_mut() {
                object.remove("source_dependencies_current");
            }
            let variants = |pin: &mut serde_json::Value| {
                let current = serde_json::to_string(&*pin).ok().map(CheckpointPin::new);
                pin["source_dependencies_current"] = false.into();
                let stale = serde_json::to_string(&*pin).ok().map(CheckpointPin::new);
                if let Some(object) = pin.as_object_mut() {
                    object.remove("source_dependencies_current");
                }
                (current, stale)
            };
            let (enriched, stale_enriched) = if reads.is_empty() {
                (None, None)
            } else {
                pin["nested_reads"] = reads.into();
                if omitted > 0 {
                    pin["nested_reads_omitted"] = omitted.into();
                }
                variants(&mut pin)
            };
            // Preserve the existing bytes for full-file batches. For mixed
            // batches qualify each entry, keeping the compact variant if the
            // alternative would drop source identities at the savings floor.
            let (qualified, stale_qualified) = if coverage.iter().any(|scope| *scope != NestedReadCoverage::FullFile)
                && let Some(entries) = pin.get_mut("nested_reads").and_then(serde_json::Value::as_array_mut)
            {
                for (entry, scope) in entries.iter_mut().zip(coverage) {
                    entry["coverage"] = serde_json::json!(scope);
                }
                variants(&mut pin)
            } else {
                (None, None)
            };
            Some(Arc::new(CheckpointPins {
                original_model_tokens: codex_utils_output_truncation::model_token_count(candidate.bounded_model_output.as_str()),
                base,
                enriched,
                qualified,
                stale_qualified,
                stale_base,
                stale_enriched,
            }))
        }).as_deref()
    }

    /// Require each serialized output pin to qualify on its own. A large
    /// argument stub must not make a too-small result or an oversized pin
    /// eligible. Then price the complete rewrite, including any optional stub.
    fn checkpoint_rewrite<'a>(
        &self,
        candidate: &'a ToolHistoryCandidate,
        call: Option<(usize, &'a ResponseItem)>,
    ) -> Option<CheckpointRewrite<'a>> {
        let pins = self.checkpoint_pins(candidate)?;
        let meets_savings = |original: usize, replacement: usize| {
            let saved = original.saturating_sub(replacement);
            original >= MINIMUM_RAW_TOKENS as usize
                && saved >= MINIMUM_SAVED_TOKENS as usize
                && saved.saturating_mul(100)
                    >= original.saturating_mul(MINIMUM_RELATIVE_SAVINGS_PERCENT as usize)
        };
        let (base, enriched, qualified) = if self.artifact_pin_source_invalidated(candidate) {
            (&pins.stale_base, &pins.stale_enriched, &pins.stale_qualified)
        } else {
            (&pins.base, &pins.enriched, &pins.qualified)
        };
        if !meets_savings(pins.original_model_tokens, base.model_tokens) {
            return None;
        }
        let argument = call.and_then(|(index, item)| checkpoint_argument(index, item));
        let score = |pin: &CheckpointPin, argument: Option<&CheckpointArgument<'_>>| {
            let raw = pins.original_model_tokens
                .saturating_add(argument.map_or(0, |argument| argument.original_tokens));
            let replacement = pin.model_tokens
                .saturating_add(argument.map_or(0, |argument| argument.stub_tokens));
            let estimate = candidate.derived.bounded_model_output_tokens
                .saturating_add(argument.map_or(0, |argument| argument.estimated_savings as u64))
                .saturating_sub(pin.estimated_tokens as u64);
            (meets_savings(raw, replacement) && estimate > 0).then_some((raw, replacement, estimate))
        };
        let enriched = qualified.iter().chain(enriched).filter(|pin| {
            meets_savings(pins.original_model_tokens, pin.model_tokens)
        });
        for pin in enriched.chain(std::iter::once(base)) {
            if let Some((original_tokens, replacement_tokens, saved_tokens_estimate)) = score(pin, argument.as_ref()) {
                return Some(CheckpointRewrite { pin, argument, original_tokens, replacement_tokens, saved_tokens_estimate });
            }
            // Omitting a low-ratio stub may preserve a previously valid pin.
            if argument.is_some()
                && let Some((original_tokens, replacement_tokens, saved_tokens_estimate)) = score(pin, None)
            {
                return Some(CheckpointRewrite { pin, argument: None, original_tokens, replacement_tokens, saved_tokens_estimate });
            }
        }
        None
    }
}

fn action_bound_supersession_identity(identity: &str) -> bool {
    let mut parts = identity.rsplitn(3, ':');
    let Some(result_sha256) = parts.next() else {
        return false;
    };
    let Some(invocation_sha256) = parts.next() else {
        return false;
    };
    parts.next().is_some() && is_sha256_hex(invocation_sha256) && is_sha256_hex(result_sha256)
}

fn tool_argument_text(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { arguments, .. } => Some(arguments),
        ResponseItem::CustomToolCall { input, .. } => Some(input),
        _ => None,
    }
}

fn checkpoint_argument(index: usize, item: &ResponseItem) -> Option<CheckpointArgument<'_>> {
    let (call_id, original, function) = match item {
        ResponseItem::FunctionCall { call_id, arguments, .. } => (call_id, arguments, true),
        ResponseItem::CustomToolCall { call_id, input, .. } => (call_id, input, false),
        _ => return None,
    };
    if original.len() <= ARGUMENT_STUB_MIN_BYTES {
        return None;
    }
    // Exact original arguments remain in the durable rollout, recoverable via
    // context:resume-state, rather than being rewritten in canonical history.
    let sha256 = sha256(original.as_bytes());
    let bytes = original.len();
    const RESTORE: &str = "read_file path=context:resume-state with resume_filter.call_id";
    let stub = if function {
        serde_json::json!({"evicted_arguments": {
            "call_id": call_id, "bytes": bytes, "sha256": sha256,
            "restore": RESTORE,
        }}).to_string()
    } else {
        format!("/* evicted_arguments call_id={call_id} bytes={bytes} sha256={sha256} restore: {RESTORE} */")
    };
    let estimated_savings = approx_token_count(original).checked_sub(approx_token_count(&stub))?;
    let original_tokens = codex_utils_output_truncation::model_token_count(original);
    let stub_tokens = codex_utils_output_truncation::model_token_count(&stub);
    (estimated_savings > 0 && original_tokens > stub_tokens).then_some(CheckpointArgument {
        index, original, sha256, stub, original_tokens, stub_tokens, estimated_savings,
    })
}

//! Prove exact normalized WebSocket history prefixes and retain verified baselines.

mod incremental;

use std::sync::Arc;
use std::time::Instant;

use codex_api::ResponsesApiRequest;
use codex_api::TextControls;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace;

use super::{ModelClient, ModelClientSession, WebsocketSession, WebsocketSetupFingerprint};

const WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION: u16 = 3;
const WEBSOCKET_HISTORY_HASH_DOMAIN: &[u8] = b"codex.websocket.history.v1";
const WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN: &[u8] = b"codex.websocket.request-properties.v2";

pub(crate) fn omit_response_item_id_from_wire(item: &ResponseItem) -> bool {
    item.id().is_some_and(|id| {
        !id.is_prefixed()
            || (id.len() > 64 && id.chars().take(65).count() > 64)
    })
}

/// The Responses API rejects the harness's omitted-result count on a client
/// tool search result, failing every direct-mode turn that searched. Durable
/// history keeps the count; `status` still reports an incomplete search.
fn omit_tool_search_count_from_wire(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::ToolSearchOutput { omitted_result_count: Some(_), .. }
    )
}

fn clear_tool_search_count(item: &mut ResponseItem) {
    if let ResponseItem::ToolSearchOutput { omitted_result_count, .. } = item {
        *omitted_result_count = None;
    }
}

fn normalized_websocket_history_item(
    item: &ResponseItem,
) -> std::borrow::Cow<'_, ResponseItem> {
    // Normal and rebuilt requests can reach prefix comparison before or after
    // wire preparation. An ID or count neither path can send is not a prefix change.
    let strip_id = omit_response_item_id_from_wire(item);
    if !strip_id
        && item.internal_chat_message_metadata_passthrough().is_none()
        && !omit_tool_search_count_from_wire(item)
    {
        return std::borrow::Cow::Borrowed(item);
    }
    let mut normalized = item.clone();
    normalized.clear_internal_chat_message_metadata_passthrough();
    clear_tool_search_count(&mut normalized);
    if strip_id {
        normalized.set_id(/*new_id*/ None);
    }
    std::borrow::Cow::Owned(normalized)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CanonicalPrefixHash {
    item_count: usize,
    digest: [u8; 32],
}

impl CanonicalPrefixHash {
    fn empty() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(WEBSOCKET_HISTORY_HASH_DOMAIN);
        hasher.update(WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION.to_be_bytes());
        Self {
            item_count: 0,
            digest: hasher.finalize().into(),
        }
    }

    fn from_iter<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> serde_json::Result<Self> {
        let mut prefix = Self::empty();
        prefix.extend_iter(items)?;
        Ok(prefix)
    }

    fn extend_items(&mut self, items: &[ResponseItem]) -> serde_json::Result<()> {
        self.extend_iter(items.iter())
    }

    fn extend_iter<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> serde_json::Result<()> {
        self.extend_iter_cancellable(items, None)
    }

    fn extend_iter_cancellable<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
        cancellation: Option<&CancellationToken>,
    ) -> serde_json::Result<()> {
        // Reuse scratch storage within this pass, not across requests. Large
        // histories otherwise allocate and grow a fresh JSON buffer per item.
        let mut serialized = Vec::new();
        for item in items {
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(serde_json::Error::io(std::io::Error::other(
                    "websocket history hashing cancelled",
                )));
            }
            let normalized = normalized_websocket_history_item(item);
            serialized.clear();
            serde_json::to_writer(&mut serialized, &codex_protocol::models::ProviderItem(&normalized))?;
            let mut hasher = Sha256::new();
            hasher.update(WEBSOCKET_HISTORY_HASH_DOMAIN);
            hasher.update(self.digest);
            hasher.update((serialized.len() as u64).to_be_bytes());
            hasher.update(&serialized);
            self.digest = hasher.finalize().into();
            self.item_count = self.item_count.saturating_add(1);
        }
        Ok(())
    }
}

/// Hashes verified against the exact current request during preparation. This
/// value travels with that request and is discarded whenever its input changes.
#[derive(Debug)]
pub(super) struct VerifiedRequestHistory {
    prefix: CanonicalPrefixHash,
    properties: [u8; 32],
}

#[derive(Debug)]
pub(super) struct PendingWebsocketHistory {
    pub(super) task: AbortOnDropHandle<serde_json::Result<VerifiedRequestHistory>>,
    pub(super) _cancel_on_drop: tokio_util::sync::DropGuard,
    pub(super) stable_context_fingerprint: [u8; 32],
}

/// A request input and the proven digest of exactly that input. A full replay
/// that still begins with these items extends the digest over its new items
/// instead of serializing and hashing the unchanged ones again. This is local
/// hashing reuse only: it never selects `previous_response_id`, and any input it
/// does not exactly prefix is hashed in full.
#[derive(Debug, Clone)]
pub(super) struct WebsocketHistorySeed {
    input: codex_api::ResponsesInput,
    prefix: CanonicalPrefixHash,
}

impl WebsocketHistorySeed {
    fn proves_prefix_of(&self, request: &ResponsesApiRequest) -> bool {
        self.prefix.item_count == self.input.len()
            && request.input.len() >= self.input.len()
            && self
                .input
                .iter()
                .zip(request.input.iter())
                .all(|(previous, current)| websocket_history_items_match(previous, current))
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct WebsocketHistoryBaseline {
    /// Monotonic diagnostic identity for the immutable request prefix. Equality
    /// of this generation is never used as proof of model-visible equivalence.
    pub(super) generation: u64,
    request_prefix: CanonicalPrefixHash,
    request_properties_fingerprint: [u8; 32],
    pub(super) stable_context_fingerprint: [u8; 32],
    provider_response_id_established: bool,
    normalization_policy_version: u16,
}

// Input is compared through the normalized prefix chain. Per-request service tier,
// delivery-only stream options, diagnostic comparisons and client metadata do not
// affect previous_response_id reuse. Keep this destructuring exhaustive so new
// fields require an explicit reuse decision.
// Both equality and fingerprinting use this same ordered projection. Tool
// choice is checked separately for generation-local changes on OpenAI Responses Lite.
fn responses_request_reuse_properties(
    request: &ResponsesApiRequest,
) -> impl serde::Serialize + PartialEq + '_ {
    let ResponsesApiRequest {
        model,
        input: _,
        tool_choice: _,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        service_tier: _,
        prompt_cache_key,
        prompt_cache_options: _,
        text,
        client_metadata: _,
    } = request;
    (
        model,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        prompt_cache_key,
        text,
    )
}

fn responses_request_properties_fingerprint(
    request: &ResponsesApiRequest,
) -> serde_json::Result<[u8; 32]> {
    let serialized = serde_json::to_vec(&responses_request_reuse_properties(request))?;
    let mut hasher = Sha256::new();
    hasher.update(WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN);
    hasher.update(WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION.to_be_bytes());
    hasher.update((serialized.len() as u64).to_be_bytes());
    hasher.update(serialized);
    Ok(hasher.finalize().into())
}

// This is intentionally not a `PartialEq` implementation: request equality includes `input` and
// `client_metadata`, while websocket reuse compares the input separately and ignores metadata.
fn responses_request_properties_match(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    responses_request_reuse_properties(previous) == responses_request_reuse_properties(current)
        && responses_request_json_serialization_matches(previous, current)
}

// Value equality ignores object insertion order, while the reuse fingerprint
// includes it. Check the JSON-bearing properties before inheriting that digest.
fn responses_request_json_serialization_matches(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    fn schema(text: &Option<TextControls>) -> Option<&Arc<serde_json::Value>> {
        text.as_ref()
            .and_then(|text| text.format.as_ref())
            .map(|format| &format.schema)
    }
    match (schema(&previous.text), schema(&current.text)) {
        (Some(previous), Some(current)) => {
            Arc::ptr_eq(previous, current) || ordered_json_values_match(previous, current)
        }
        (None, None) => true,
        _ => false,
    }
}

pub(super) fn ordered_json_values_match(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    if std::ptr::eq(previous, current) {
        return true;
    }
    match (previous, current) {
        (serde_json::Value::Object(previous), serde_json::Value::Object(current)) => {
            previous.len() == current.len()
                && previous.iter().zip(current.iter()).all(|((previous_key, previous), (current_key, current))| {
                    previous_key == current_key && ordered_json_values_match(previous, current)
                })
        }
        (serde_json::Value::Array(previous), serde_json::Value::Array(current)) => {
            ordered_json_slices_match(previous, current)
        }
        // The workspace enables arbitrary_precision, retaining the exact lexeme.
        (serde_json::Value::Number(previous), serde_json::Value::Number(current)) => {
            previous.as_str() == current.as_str()
        }
        _ => previous == current,
    }
}

fn ordered_json_slices_match(previous: &[serde_json::Value], current: &[serde_json::Value]) -> bool {
    previous.len() == current.len()
        && previous
            .iter()
            .zip(current)
            .all(|(previous, current)| ordered_json_values_match(previous, current))
}

// Keep opaque history unchanged on the wire. Value equality alone does not
// prove that the provider saw the same declaration, arguments or error.
fn response_item_json_matches(previous: &ResponseItem, current: &ResponseItem) -> bool {
    match (previous, current) {
        (
            ResponseItem::AdditionalTools { tools: previous, .. },
            ResponseItem::AdditionalTools { tools: current, .. },
        ) => Arc::ptr_eq(previous, current) || ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchOutput { tools: previous, .. },
            ResponseItem::ToolSearchOutput { tools: current, .. },
        ) => ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchCall { arguments: previous, .. },
            ResponseItem::ToolSearchCall { arguments: current, .. },
        ) => ordered_json_values_match(previous, current),
        (
            ResponseItem::ImageGenerationCall { error: previous, .. },
            ResponseItem::ImageGenerationCall { error: current, .. },
        ) => match (previous, current) {
            (Some(previous), Some(current)) => ordered_json_values_match(previous, current),
            (None, None) => true,
            _ => false,
        },
        // The caller has already checked the item variant and non-JSON fields.
        _ => true,
    }
}

/// The exact prefix rule: equal after wire normalization, and opaque JSON
/// unchanged in key order and numeric lexeme.
pub(crate) fn websocket_history_items_match(
    previous: &ResponseItem,
    current: &ResponseItem,
) -> bool {
    (previous == current
        || normalized_websocket_history_item(previous)
            == normalized_websocket_history_item(current))
        && response_item_json_matches(previous, current)
}

fn rebase_empty_startup_prewarm_stable_context(
    baseline: &mut WebsocketHistoryBaseline,
    previous_request_input_empty: bool,
    stable_context_fingerprint: [u8; 32],
) -> bool {
    if baseline.stable_context_fingerprint == stable_context_fingerprint {
        return true;
    }
    if baseline.request_prefix.item_count != 0 || !previous_request_input_empty {
        return false;
    }
    baseline.stable_context_fingerprint = stable_context_fingerprint;
    true
}

impl WebsocketSession {
    pub(super) async fn is_compatible_startup_prewarm(
        &mut self,
        setup_fingerprint: Option<WebsocketSetupFingerprint>,
        request: &ResponsesApiRequest,
        stable_context_fingerprint: [u8; 32],
    ) -> bool {
        let (Some(setup_fingerprint), Some(connection), Some(previous_request), Some(baseline)) = (
            setup_fingerprint,
            self.connection.as_ref(),
            self.last_request.as_ref(),
            self.last_request_history.as_ref(),
        ) else {
            return false;
        };
        if self.setup_fingerprint != Some(setup_fingerprint)
            || connection.is_closed().await
            || !self.last_response_from_untraced_warmup
            || (self.last_response_rx.is_none() && self.last_response.is_none())
            || baseline.normalization_policy_version
                != WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION
            || previous_request.tool_choice != request.tool_choice
            || !responses_request_properties_match(previous_request, request)
            || responses_request_properties_fingerprint(request).ok()
                != Some(baseline.request_properties_fingerprint)
            || request.input.len() < baseline.request_prefix.item_count
        {
            return false;
        }
        if CanonicalPrefixHash::from_iter(
            request
                .input
                .iter()
                .take(baseline.request_prefix.item_count),
        )
        .ok()
            != Some(baseline.request_prefix)
        {
            return false;
        }

        // The startup request deliberately has an empty input prefix. It therefore cannot have
        // established any provider-side stable context: the complete first-turn input will still
        // be sent as the delta. Rebase only that empty proof to the realized first-turn manifest.
        // A non-empty warmup prefix remains fail-closed because it may already have established
        // context that the projected request omits.
        let previous_request_input_empty = previous_request.input.is_empty();
        let Some(baseline) = self.last_request_history.as_mut() else {
            return false;
        };
        rebase_empty_startup_prewarm_stable_context(
            baseline,
            previous_request_input_empty,
            stable_context_fingerprint,
        )
    }

    pub(super) async fn has_compatible_startup_transport(
        &self,
        setup_fingerprint: Option<WebsocketSetupFingerprint>,
    ) -> bool {
        let (Some(setup_fingerprint), Some(connection)) =
            (setup_fingerprint, self.connection.as_ref())
        else {
            return false;
        };
        self.setup_fingerprint == Some(setup_fingerprint) && !connection.is_closed().await
    }

    /// The installed proof of `last_request`'s whole input, if there is one.
    pub(super) fn proven_history_seed(&self) -> Option<WebsocketHistorySeed> {
        let request = self.last_request.as_ref()?;
        let baseline = self.last_request_history.as_ref()?;
        (baseline.normalization_policy_version == WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION
            && baseline.request_prefix.item_count == request.input.len())
        .then(|| WebsocketHistorySeed {
            input: request.input.clone(),
            prefix: baseline.request_prefix,
        })
    }
}

impl ModelClient {
    pub(super) fn prepare_response_items_for_request(&self, input: &mut codex_api::ResponsesInput) {
        // Keep durable IDs intact in history, including legacy IDs that
        // cannot be sent to the provider.
        input.rewrite_items(|item| {
            let omit_id = omit_response_item_id_from_wire(item);
            if !omit_id && !omit_tool_search_count_from_wire(item) {
                return None;
            }
            let mut rewritten = item.clone();
            if omit_id {
                rewritten.set_id(/*new_id*/ None);
            }
            clear_tool_search_count(&mut rewritten);
            Some(rewritten)
        });
    }
}

impl ModelClientSession {
    pub(super) fn compute_websocket_history(
        request: &ResponsesApiRequest,
        seed: Option<&WebsocketHistorySeed>,
        cancellation: Option<&CancellationToken>,
    ) -> serde_json::Result<VerifiedRequestHistory> {
        // An unknown, shorter or diverged lineage starts from the empty digest,
        // which is the complete hash this always computed.
        let mut prefix = seed
            .filter(|seed| seed.proves_prefix_of(request))
            .map_or_else(CanonicalPrefixHash::empty, |seed| seed.prefix);
        if seed.is_some() {
            if prefix.item_count > 0 {
                trace!(target: "codex_core::client",
                    reused_items = prefix.item_count,
                    request_items = request.input.len(),
                    "websocket history proof extended the previous proven input"
                );
            } else {
                trace!(target: "codex_core::client",
                    request_items = request.input.len(),
                    "websocket history proof hashed in full; the previous proven input was not reused"
                );
            }
        }
        prefix.extend_iter_cancellable(
            request.input.iter().skip(prefix.item_count),
            cancellation,
        )?;
        Ok(VerifiedRequestHistory {
            prefix,
            properties: responses_request_properties_fingerprint(request)?,
        })
    }

    pub(super) fn spawn_websocket_history(
        &self,
        request: &ResponsesApiRequest,
        stable_context_fingerprint: [u8; 32],
    ) -> PendingWebsocketHistory {
        let request = request.clone();
        // The predecessor's proof when inheritance alone failed, or the
        // one a transport reset retired. The worker verifies either.
        let seed = self
            .websocket_session
            .proven_history_seed()
            .or_else(|| self.websocket_session.history_seed.clone());
        let cancellation = CancellationToken::new();
        let cancel_on_drop = cancellation.clone().drop_guard();
        PendingWebsocketHistory {
            task: AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                Self::compute_websocket_history(
                    &request,
                    seed.as_ref(),
                    Some(&cancellation),
                )
            })),
            _cancel_on_drop: cancel_on_drop,
            stable_context_fingerprint,
        }
    }

    pub(super) async fn resolve_pending_websocket_history(&mut self) {
        let Some(pending) = self.websocket_session.pending_history.take() else {
            return;
        };
        // Only an unfinished proof holds this dispatch; record how long.
        let waited_from = (!pending.task.is_finished()).then(Instant::now);
        let proof = pending.task.await;
        if let Some(waited_from) = waited_from {
            trace!(target: "codex_core::client",
                elapsed = ?waited_from.elapsed(),
                "dispatch waited for the websocket history proof"
            );
        }
        let proof = match proof {
            Ok(proof) => proof,
            Err(err) => {
                trace!(target: "codex_core::client", %err, "websocket history hashing task unavailable");
                return;
            }
        };
        self.remember_verified_request_history(pending.stable_context_fingerprint, proof);
    }

    pub(super) fn remember_verified_request_history(
        &mut self,
        stable_context_fingerprint: [u8; 32],
        proof: serde_json::Result<VerifiedRequestHistory>,
    ) {
        self.websocket_session.next_history_generation = self
            .websocket_session
            .next_history_generation
            .wrapping_add(1)
            .max(1);
        let generation = self.websocket_session.next_history_generation;
        self.websocket_session.last_request_history =
            match proof {
                Ok(VerifiedRequestHistory {
                    prefix: request_prefix,
                    properties: request_properties_fingerprint,
                }) => {
                    // The installed proof supersedes one a reset retired.
                    self.websocket_session.history_seed = None;
                    Some(WebsocketHistoryBaseline {
                        generation,
                        request_prefix,
                        request_properties_fingerprint,
                        stable_context_fingerprint,
                        provider_response_id_established: false,
                        normalization_policy_version:
                            WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION,
                    })
                }
                Err(err) => {
                    trace!(target: "codex_core::client",
                        history_generation = generation,
                        %err,
                        "websocket history hashing unavailable; retaining full-comparison fallback"
                    );
                    None
                }
            };
    }
}

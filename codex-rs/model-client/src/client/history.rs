//! Prove exact normalized WebSocket history prefixes and retain verified baselines.

mod incremental;
mod wire_equality;

use std::time::Instant;

use codex_api::ResponsesApiRequest;
use codex_protocol::models::ResponseItem;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::trace;

use super::{ModelClient, ModelClientSession, WebsocketSession};
pub(crate) use wire_equality::omit_response_item_id_from_wire;
pub(crate) use wire_equality::websocket_history_items_match;
pub(super) use wire_equality::ordered_json_values_match;
use wire_equality::clear_tool_search_count;
use wire_equality::normalized_websocket_history_item;
use wire_equality::omit_tool_search_count_from_wire;
use wire_equality::responses_request_properties_fingerprint;
use wire_equality::responses_request_properties_match;

const WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION: u16 = 3;
const WEBSOCKET_HISTORY_HASH_DOMAIN: &[u8] = b"codex.websocket.history.v1";
const WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN: &[u8] = b"codex.websocket.request-properties.v2";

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

impl WebsocketSession {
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
    fn compute_websocket_history(
        request: &ResponsesApiRequest,
        seed: Option<&WebsocketHistorySeed>,
        cancellation: &CancellationToken,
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
            Some(cancellation),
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
                    &cancellation,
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

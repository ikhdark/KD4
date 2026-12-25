//! Owns the response metadata carried by a WebSocket upgrade.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;

use codex_protocol::openai_models::ModelCatalogHint;
use codex_protocol::protocol::RateLimitSnapshot;
use http::HeaderMap;

use crate::rate_limits::parse_all_rate_limits;
use crate::responses::ResponseEvent;
use crate::responses::SafetyBufferingTreatment;
use crate::safety_buffering::treatment_from_headers;
use super::MODEL_HEADERS;
use crate::requests::headers::REQUEST_ID_HEADER;
use super::ScopedTokenReceiptLimit;
use super::X_CODEX_TURN_STATE_HEADER;
use super::X_REASONING_INCLUDED_HEADER;
use super::catalog_hint;
use super::model_name;

/// Metadata returned by the Responses WebSocket upgrade.
#[derive(Debug, Clone)]
pub(crate) struct ResponsesStreamMetadata {
    pub(crate) scoped_receipt_limit: ScopedTokenReceiptLimit,
    rate_limit_snapshots: Vec<RateLimitSnapshot>,
    pub(crate) catalog_hint: Option<ModelCatalogHint>,
    pub(super) server_model: Option<String>,
    reasoning_included: bool,
    upstream_request_id: Option<String>,
    pub(super) safety_buffering_treatment: SafetyBufferingTreatment,
    upgrade_owner: Weak<OnceLock<String>>,
}

impl Default for ResponsesStreamMetadata {
    fn default() -> Self {
        Self::from_headers(&HeaderMap::new(), None)
    }
}

impl ResponsesStreamMetadata {
    pub(crate) fn from_headers(
        headers: &HeaderMap,
        turn_state: Option<&Arc<OnceLock<String>>>,
    ) -> Self {
        // Never retain a turn's upgrade token in reusable connection metadata.
        if let Some(state) = turn_state
            && let Some(value) = header_string(headers, X_CODEX_TURN_STATE_HEADER)
            && !value.trim().is_empty()
        {
            let _ = state.set(value);
        }
        Self {
            scoped_receipt_limit: ScopedTokenReceiptLimit::default(),
            rate_limit_snapshots: parse_all_rate_limits(headers),
            catalog_hint: catalog_hint(|name| headers.get(name)?.to_str().ok()),
            server_model: MODEL_HEADERS.into_iter().find_map(|name| {
                model_name(headers.get(name)?.to_str().ok()?).map(str::to_owned)
            }),
            reasoning_included: headers
                .get(X_REASONING_INCLUDED_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
            upstream_request_id: header_string(headers, REQUEST_ID_HEADER),
            safety_buffering_treatment: treatment_from_headers(headers).unwrap_or_default(),
            upgrade_owner: turn_state.map(Arc::downgrade).unwrap_or_default(),
        }
    }

    pub(crate) fn initial_events(&self) -> Vec<ResponseEvent> {
        self.initial_events_with_handshake_metadata(true)
    }

    pub(crate) fn reused_websocket_initial_events(&self) -> Vec<ResponseEvent> {
        self.initial_events_with_handshake_metadata(false)
    }

    fn initial_events_with_handshake_metadata(
        &self,
        include_handshake_metadata: bool,
    ) -> Vec<ResponseEvent> {
        let mut events = Vec::new();
        if let Some(model) = self.server_model.clone() {
            events.push(ResponseEvent::ServerModel(model));
        }
        if include_handshake_metadata {
            events.extend(
                self.rate_limit_snapshots
                    .iter()
                    .cloned()
                    .map(ResponseEvent::RateLimits),
            );
        }
        if self.reasoning_included {
            events.push(ResponseEvent::ServerReasoningIncluded(true));
        }
        events
    }

    pub(crate) fn owns_upgrade(&self, state: &Arc<OnceLock<String>>) -> bool {
        self.upgrade_owner.ptr_eq(&Arc::downgrade(state))
    }

    pub(crate) fn upstream_request_id(&self) -> Option<&str> {
        self.upstream_request_id.as_deref()
    }

    pub(crate) fn reasoning_included(&self) -> bool {
        self.reasoning_included
    }

    pub(crate) fn models_etag_present(&self) -> bool {
        matches!(self.catalog_hint, Some(ModelCatalogHint::Catalog(_) | ModelCatalogHint::Both { .. }))
    }

    pub(crate) fn server_model_present(&self) -> bool {
        self.server_model.is_some()
    }
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

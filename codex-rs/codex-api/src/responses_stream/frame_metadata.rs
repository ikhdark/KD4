//! Owns extraction of optional metadata from one decoded frame.

use std::borrow::Cow;

use codex_protocol::openai_models::ModelCatalogHint;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use serde::Deserialize;
use serde_json::Value;

use crate::responses::SafetyBuffering;
use crate::responses::SafetyBufferingTreatment;
use super::MODEL_HEADERS;
use super::ResponsesStreamEvent;
use super::TRUSTED_ACCESS_FOR_CYBER_VERIFICATION;
use super::X_CODEX_TURN_STATE_HEADER;
use super::catalog_hint;
use super::frame_kind::FrameKind;
use super::model_name;

impl ResponsesStreamEvent<'_> {

    pub(crate) fn response_model(&self) -> Option<&str> {
        self.response
            .as_ref()
            .and_then(|response| response.headers.as_ref())
            .and_then(header_openai_model_value_from_json)
            .or_else(|| {
                self.headers
                    .as_ref()
                    .and_then(header_openai_model_value_from_json)
            })
    }

    pub(super) fn catalog_hint(&self) -> Option<ModelCatalogHint> {
        if !matches!(self.kind, FrameKind::CodexMetadata | FrameKind::Metadata) {
            return None;
        }
        let headers = self.headers.as_ref()?.as_object()?;
        catalog_hint(|name| {
            headers.iter().find_map(|(key, value)| {
                key.eq_ignore_ascii_case(name).then(|| json_value_as_string(value)).flatten()
            })
        })
    }

    pub(super) fn turn_state(&self) -> Option<String> {
        matches!(self.kind, FrameKind::Metadata | FrameKind::CodexMetadata)
            .then(|| {
                self.headers
                    .as_ref()
                    .and_then(header_turn_state_value_from_json)
            })
            .flatten()
    }

    pub(crate) fn model_verifications(&self) -> Option<Vec<ModelVerification>> {
        (self.kind == FrameKind::Metadata)
            .then(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("openai_verification_recommendation"))
                    .and_then(model_verifications_from_json_value)
            })
            .flatten()
    }

    pub(super) fn turn_moderation_metadata(&self) -> Option<TurnModerationMetadataEvent> {
        (self.kind == FrameKind::Metadata)
            .then(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("openai_chatgpt_moderation_metadata"))
                    .cloned()
                    .map(|metadata| TurnModerationMetadataEvent { metadata })
            })
            .flatten()
    }

    pub(crate) fn safety_buffering(
        &self,
        treatment: &SafetyBufferingTreatment,
    ) -> Option<SafetyBuffering> {
        let value = self.safety_buffering.as_ref()?;
        let retry_model_present = value.as_object()?.contains_key("retry_model");
        let mut buffering = SafetyBuffering::deserialize(value).ok()?;
        buffering.show_buffering_ui = true;
        if !retry_model_present {
            buffering.faster_model.clone_from(&treatment.faster_model);
        }
        Some(buffering)
    }
}

fn header_openai_model_value_from_json(value: &Value) -> Option<&str> {
    let headers = value.as_object()?;
    MODEL_HEADERS.into_iter().find_map(|header| {
        headers.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case(header)
                .then(|| json_value_as_string(value).and_then(model_name))
                .flatten()
        })
    })
}

fn header_turn_state_value_from_json(value: &Value) -> Option<String> {
    value.as_object()?.iter().find_map(|(name, value)| {
        name.eq_ignore_ascii_case(X_CODEX_TURN_STATE_HEADER)
            .then(|| {
                json_value_as_string(value)
                    .filter(|state| !state.trim().is_empty() && HeaderValue::from_str(state).is_ok())
                    .map(str::to_owned)
            })
            .flatten()
    })
}

fn model_verifications_from_json_value(value: &Value) -> Option<Vec<ModelVerification>> {
    let verifications = value
        .as_array()
        .map(|items| {
            let mut verifications = Vec::new();
            for verification in items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(parse_model_verification)
            {
                if !verifications.contains(&verification) {
                    verifications.push(verification);
                }
            }
            verifications
        })
        .unwrap_or_default();
    (!verifications.is_empty()).then_some(verifications)
}

fn parse_model_verification(value: &str) -> Option<ModelVerification> {
    match value {
        TRUSTED_ACCESS_FOR_CYBER_VERIFICATION => Some(ModelVerification::TrustedAccessForCyber),
        _ => None,
    }
}

fn json_value_as_string(value: &Value) -> Option<&str> {
    match value {
        Value::String(value) => Some(value.as_str()),
        Value::Array(items) => items.first().and_then(json_value_as_string),
        _ => None,
    }
}

pub(crate) fn json_headers_to_http_headers<'a>(
    headers: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> HeaderMap {
    let mut mapped = HeaderMap::new();
    for (name, value) in headers {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Some(header_value) = json_header_value(value) else {
            continue;
        };
        if mapped.len() >= 1024 && !mapped.contains_key(&header_name) {
            break;
        }
        if mapped.try_insert(header_name, header_value).is_err() {
            break;
        }
    }
    mapped
}

fn json_header_value(value: &Value) -> Option<HeaderValue> {
    let value = match value {
        Value::String(value) => Cow::Borrowed(value.as_str()),
        Value::Number(value) => Cow::Owned(value.to_string()),
        Value::Bool(value) => Cow::Owned(value.to_string()),
        _ => return None,
    };
    HeaderValue::from_str(&value).ok()
}

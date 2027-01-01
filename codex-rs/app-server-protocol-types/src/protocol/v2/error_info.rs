//! Owns the open error classification sent to clients.

use std::fmt;

use codex_protocol::protocol::CodexErrorInfo as CoreCodexErrorInfo;
use codex_protocol::protocol::NonSteerableTurnKind as CoreNonSteerableTurnKind;
use codex_protocol::protocol::ReplayDisposition as CoreReplayDisposition;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde::de::IgnoredAny;
use serde::de::MapAccess;
use serde::de::Visitor;
use ts_rs::TS;

use crate::protocol::v2::shared::v2_enum_from_core;

const KNOWN_VARIANT_PAYLOAD_INVALID: &str = "invalid payload for known error variant";
const SINGLE_TAGGED_VARIANT_EXPECTED: &str = "expected a single externally tagged error variant";

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum NonSteerableTurnKind from CoreNonSteerableTurnKind {
        Compact,
    }
}

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum ReplayDisposition from CoreReplayDisposition {
        /// The provider may have accepted the generation. Continue from known work; do not resend it.
        DoNotReplayOutcomeUnknown,
    }
}

/// This translation layer make sure that we expose codex error code in camel case.
///
/// When an upstream HTTP status is available (for example, from the Responses API or a provider),
/// it is forwarded in `httpStatusCode` on the relevant `codexErrorInfo` variant.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CodexErrorInfo {
    ContextWindowExceeded,
    UsageLimitExceeded,
    ServerOverloaded,
    CyberPolicy,
    HttpConnectionFailed {
        #[serde(rename = "httpStatusCode")]
        #[ts(rename = "httpStatusCode")]
        http_status_code: Option<u16>,
    },
    /// Failed to connect to the response SSE stream.
    ResponseStreamConnectionFailed {
        #[serde(rename = "httpStatusCode")]
        #[ts(rename = "httpStatusCode")]
        http_status_code: Option<u16>,
    },
    InternalServerError,
    Unauthorized,
    BadRequest,
    ThreadRollbackFailed,
    /// The response SSE stream disconnected in the middle of a turn before completion.
    ResponseStreamDisconnected {
        #[serde(rename = "httpStatusCode")]
        #[ts(rename = "httpStatusCode")]
        http_status_code: Option<u16>,
    },
    /// Reached the retry limit for responses.
    ResponseTooManyFailedAttempts {
        #[serde(rename = "httpStatusCode")]
        #[ts(rename = "httpStatusCode")]
        http_status_code: Option<u16>,
    },
    /// Returned when `turn/start` or `turn/steer` is submitted while the current active turn
    /// cannot accept same-turn steering, for example manual `/compact`.
    ActiveTurnNotSteerable {
        #[serde(rename = "turnKind")]
        #[ts(rename = "turnKind")]
        turn_kind: NonSteerableTurnKind,
    },
    #[serde(
        untagged,
        serialize_with = "serialize_other_codex_error_info",
        deserialize_with = "deserialize_other_codex_error_info"
    )]
    #[ts(type = "\"other\" | string | { [key: string]: unknown }")]
    Other,
}

fn serialize_other_codex_error_info<S>(serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str("other")
}

fn deserialize_other_codex_error_info<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OtherError;

    impl<'de> Visitor<'de> for OtherError {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an error string or object")
        }

        fn visit_str<E: serde::de::Error>(self, tag: &str) -> Result<(), E> {
            if tag == "other" || !is_known_codex_error_info_tag(tag) {
                Ok(())
            } else {
                Err(E::custom(KNOWN_VARIANT_PAYLOAD_INVALID))
            }
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let Some(first) = map.next_key::<String>()? else {
                return Err(serde::de::Error::custom(
                    SINGLE_TAGGED_VARIANT_EXPECTED,
                ));
            };
            map.next_value::<IgnoredAny>()?;
            while let Some(key) = map.next_key::<String>()? {
                // Preserve the distinct-key count of the previous JSON map.
                if key != first {
                    return Err(serde::de::Error::custom(
                        SINGLE_TAGGED_VARIANT_EXPECTED,
                    ));
                }
                map.next_value::<IgnoredAny>()?;
            }

            // A failed known tagged variant must not fall back to Other.
            if is_known_codex_error_info_tag(&first) {
                Err(serde::de::Error::custom(KNOWN_VARIANT_PAYLOAD_INVALID))
            } else {
                Ok(())
            }
        }
    }

    deserializer.deserialize_any(OtherError)
}

fn is_known_codex_error_info_tag(tag: &str) -> bool {
    matches!(tag,
        "contextWindowExceeded" | "usageLimitExceeded" | "serverOverloaded"
            | "cyberPolicy" | "httpConnectionFailed" | "responseStreamConnectionFailed"
            | "internalServerError" | "unauthorized" | "badRequest"
            | "threadRollbackFailed" | "sandboxError" | "responseStreamDisconnected"
            | "responseTooManyFailedAttempts" | "activeTurnNotSteerable" | "other")
}

impl From<CoreCodexErrorInfo> for CodexErrorInfo {
    fn from(value: CoreCodexErrorInfo) -> Self {
        match value {
            CoreCodexErrorInfo::ContextWindowExceeded => CodexErrorInfo::ContextWindowExceeded,
            CoreCodexErrorInfo::UsageLimitExceeded => CodexErrorInfo::UsageLimitExceeded,
            CoreCodexErrorInfo::ServerOverloaded => CodexErrorInfo::ServerOverloaded,
            CoreCodexErrorInfo::CyberPolicy => CodexErrorInfo::CyberPolicy,
            CoreCodexErrorInfo::HttpConnectionFailed { http_status_code } => {
                CodexErrorInfo::HttpConnectionFailed { http_status_code }
            }
            CoreCodexErrorInfo::ResponseStreamConnectionFailed { http_status_code } => {
                CodexErrorInfo::ResponseStreamConnectionFailed { http_status_code }
            }
            CoreCodexErrorInfo::InternalServerError => CodexErrorInfo::InternalServerError,
            CoreCodexErrorInfo::Unauthorized => CodexErrorInfo::Unauthorized,
            CoreCodexErrorInfo::BadRequest => CodexErrorInfo::BadRequest,
            CoreCodexErrorInfo::ThreadRollbackFailed => CodexErrorInfo::ThreadRollbackFailed,
            CoreCodexErrorInfo::ResponseStreamDisconnected { http_status_code } => {
                CodexErrorInfo::ResponseStreamDisconnected { http_status_code }
            }
            CoreCodexErrorInfo::ResponseTooManyFailedAttempts { http_status_code } => {
                CodexErrorInfo::ResponseTooManyFailedAttempts { http_status_code }
            }
            CoreCodexErrorInfo::ActiveTurnNotSteerable { turn_kind } => {
                CodexErrorInfo::ActiveTurnNotSteerable {
                    turn_kind: turn_kind.into(),
                }
            }
            CoreCodexErrorInfo::Other => CodexErrorInfo::Other,
        }
    }
}

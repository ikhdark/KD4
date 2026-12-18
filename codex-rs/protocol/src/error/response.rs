//! Response transport, provider and quota failures and their user-facing messages.

use chrono::DateTime;
use chrono::Datelike;
use chrono::Local;
use chrono::Utc;
use codex_network_types::RetryAfter;
use http::StatusCode;
use serde::de::DeserializeSeed;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use thiserror::Error;

use crate::auth::KnownPlan;
use crate::auth::PlanType;
use crate::protocol::RateLimitReachedType;
use crate::protocol::RateLimitSnapshot;

/// Provider-declared termination, distinct from a lost transport. The turn owner
/// must not replay an unchanged request or treat partial output as completion.
#[derive(Debug, Error)]
#[error("Incomplete response {response_id:?}, reason: {reason}")]
pub struct IncompleteResponse {
    pub response_id: Option<String>,
    pub reason: String,
    pub token_usage: Option<crate::protocol::TokenUsage>,
}

#[derive(Debug)]
pub struct ConnectionFailedError {
    pub message: String,
    pub status: Option<StatusCode>,
}

impl std::fmt::Display for ConnectionFailedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Connection failed: {}", self.message)
    }
}

/// A provider rejection or local before-write refusal proves no sampling was accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebsocketRecoveryReason {
    PreviousResponseNotFound,
    ConnectionLimitReached,
    ConnectionClosedBeforeDispatch,
    /// Close 1009 before any text proves a transport-size rejection, not accepted sampling.
    MessageTooLarge,
}

#[derive(Debug, Default)]
pub struct ResponseStreamFailed {
    pub message: String,
    pub status: Option<StatusCode>,
    pub request_id: Option<String>,
    /// The provider went silent beyond the idle or model-progress deadline.
    /// Silence provides no evidence that a dispatched request can be retried.
    pub idle_timeout: bool,
    /// The close code invites another connection. This describes the socket,
    /// not whether the model request was accepted or is safe to repeat.
    pub reconnectable_close: bool,
    /// Post-dispatch interruption identified by the response transport, not by
    /// parsing an error message or inferring that replay is safe.
    pub connection_interrupted: bool,
    /// RFC 6455 connection close code (1005 when the frame carried none).
    pub close_code: Option<u16>,
}

impl std::fmt::Display for ResponseStreamFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Error while reading the server response: {}{}",
            self.message,
            self.request_id
                .as_ref()
                .map(|id| format!(", request id: {id}"))
                .unwrap_or_default()
        )
    }
}

#[derive(Debug)]
pub struct UnexpectedResponseError {
    pub retry_after: Option<RetryAfter>,
    pub status: StatusCode,
    pub body: String,
    pub user_message: Option<String>,
    pub url: Option<String>,
    pub cf_ray: Option<String>,
    pub request_id: Option<String>,
    pub identity_authorization_error: Option<String>,
    pub identity_error_code: Option<String>,
    /// The provider sent this status before accepting any response on the
    /// stream, so the request was refused rather than left with an unknown outcome.
    pub refused_before_acceptance: bool,
}

const UNEXPECTED_RESPONSE_BODY_MAX_BYTES: usize = 1000;

/// Validate the full JSON body, keeping only the last error.message and
/// truncating it before allocating owned display text.
fn bounded_response_message(body: &str) -> Option<String> {
    #[derive(Clone, Copy)]
    enum Probe {
        Object(&'static str),
        Error,
        Message,
        Ignore,
    }

    impl<'de> DeserializeSeed<'de> for Probe {
        type Value = Option<String>;

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> std::result::Result<Self::Value, D::Error> {
            de.deserialize_any(self)
        }
    }

    struct Field(Option<&'static str>);

    impl<'de> DeserializeSeed<'de> for Field {
        type Value = bool;

        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> std::result::Result<bool, D::Error> {
            de.deserialize_str(self)
        }
    }

    impl<'de> Visitor<'de> for Field {
        type Value = bool;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a response field name")
        }

        fn visit_str<E: serde::de::Error>(self, field: &str) -> std::result::Result<bool, E> {
            Ok(self.0 == Some(field))
        }
    }

    impl<'de> Visitor<'de> for Probe {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON response")
        }

        fn visit_bool<E: serde::de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: serde::de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: serde::de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: serde::de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, msg: &str) -> std::result::Result<Self::Value, E> {
            let msg = msg.trim();
            Ok((matches!(self, Self::Message) && !msg.is_empty())
                .then(|| truncate_with_ellipsis(msg, UNEXPECTED_RESPONSE_BODY_MAX_BYTES)))
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Self::Value, M::Error> {
            let (key, selected) = match self {
                Self::Object(key) => (Some(key), Self::Error),
                Self::Error => (Some("message"), Self::Message),
                _ => (None, Self::Ignore),
            };
            let mut message = None;
            while let Some(matches) = map.next_key_seed(Field(key))? {
                let value = map.next_value_seed(if matches { selected } else { Self::Ignore })?;
                if matches {
                    message = value;
                }
            }
            Ok(message)
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> std::result::Result<Self::Value, S::Error> {
            while seq.next_element_seed(Self::Ignore)?.is_some() {}
            Ok(None)
        }
    }

    let mut de = serde_json::Deserializer::from_str(body);
    let message = Probe::Object("error").deserialize(&mut de).ok()?;
    de.end().ok()?;
    message
}

impl UnexpectedResponseError {
    /// Prepare the default display text once when mapping an owned provider
    /// error. Explicit provider/customer messages still take precedence; the
    /// raw body remains available for diagnostics and classification.
    pub fn prepare_display(&mut self) {
        if self.user_message.is_none() {
            self.user_message = Some(format!(
                "unexpected status {}: {}",
                self.status,
                self.display_body()
            ));
        }
    }

    fn display_body(&self) -> String {
        if let Some(message) = bounded_response_message(&self.body) {
            return message;
        }
        let body = self.body.trim();
        if body.is_empty() {
            return "Unknown error".to_string();
        }

        truncate_with_ellipsis(body, UNEXPECTED_RESPONSE_BODY_MAX_BYTES)
    }
}

impl std::fmt::Display for UnexpectedResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(user_message) = &self.user_message {
            f.write_str(user_message)?;
        } else {
            write!(f, "unexpected status {}: {}", self.status, self.display_body())?;
        }
        if let Some(url) = &self.url {
            write!(f, ", url: {url}")?;
        }
        if let Some(cf_ray) = &self.cf_ray {
            write!(f, ", cf-ray: {cf_ray}")?;
        }
        if let Some(id) = &self.request_id {
            write!(f, ", request id: {id}")?;
        }
        if let Some(auth_error) = &self.identity_authorization_error {
            write!(f, ", auth error: {auth_error}")?;
        }
        if let Some(error_code) = &self.identity_error_code {
            write!(f, ", auth error code: {error_code}")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnexpectedResponseError {}

fn truncate_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }

    let mut cut = max_bytes;
    while !text.is_char_boundary(cut) {
        cut = cut.saturating_sub(1);
    }
    let mut truncated = text[..cut].to_string();
    truncated.push_str("...");
    truncated
}

#[derive(Debug)]
pub struct RetryLimitReachedError {
    pub retry_after: Option<RetryAfter>,
    pub status: StatusCode,
    pub request_id: Option<String>,
}

impl std::fmt::Display for RetryLimitReachedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exceeded retry limit, last status: {}{}",
            self.status,
            self.request_id
                .as_ref()
                .map(|id| format!(", request id: {id}"))
                .unwrap_or_default()
        )
    }
}

#[derive(Debug)]
pub struct UsageLimitReachedError {
    pub plan_type: Option<PlanType>,
    pub resets_at: Option<DateTime<Utc>>,
    pub rate_limits: Option<Box<RateLimitSnapshot>>,
    pub promo_message: Option<String>,
    pub rate_limit_reached_type: Option<RateLimitReachedType>,
}

impl std::fmt::Display for UsageLimitReachedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(rate_limit_reached_type) = self.rate_limit_reached_type {
            match rate_limit_reached_type {
                RateLimitReachedType::WorkspaceOwnerCreditsDepleted => {
                    return write!(
                        f,
                        "Your workspace is out of credits. Add credits to continue."
                    );
                }
                RateLimitReachedType::WorkspaceMemberCreditsDepleted => {
                    return write!(
                        f,
                        "Your workspace is out of credits. Ask your workspace owner to refill in order to continue."
                    );
                }
                RateLimitReachedType::WorkspaceOwnerUsageLimitReached => {
                    return write!(
                        f,
                        "You hit your spend cap set in your workspace. Increase your spend cap to continue."
                    );
                }
                RateLimitReachedType::WorkspaceMemberUsageLimitReached => {
                    return write!(
                        f,
                        "You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue."
                    );
                }
                RateLimitReachedType::RateLimitReached => {
                    // Generic limits intentionally use the existing promo or plan copy below.
                }
            }
        }

        if let Some(limit_name) = self
            .rate_limits
            .as_ref()
            .and_then(|snapshot| snapshot.limit_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            && !limit_name.eq_ignore_ascii_case("codex")
        {
            return write!(
                f,
                "You've hit your usage limit for {limit_name}. Switch to another model now,{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            );
        }

        if let Some(promo_message) = &self.promo_message {
            return write!(
                f,
                "You've hit your usage limit. {promo_message},{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            );
        }

        let message = match self.plan_type.as_ref() {
            Some(PlanType::Known(KnownPlan::Plus)) => format!(
                "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits{}",
                retry_suffix_after_or(self.resets_at.as_ref())
            ),
            Some(PlanType::Known(
                KnownPlan::Team
                | KnownPlan::SelfServeBusinessProLite
                | KnownPlan::SelfServeBusinessUsageBased
                | KnownPlan::Business
                | KnownPlan::Ent26
                | KnownPlan::EnterpriseCbpAutomation
                | KnownPlan::EnterpriseCbpUsageBased,
            )) => {
                format!(
                    "You've hit your usage limit. To get more access now, send a request to your admin{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Free)) | Some(PlanType::Known(KnownPlan::Go)) => {
                format!(
                    "You've hit your usage limit. Upgrade to Plus to continue using Codex (https://chatgpt.com/explore/plus),{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Pro | KnownPlan::ProLite | KnownPlan::ProMax)) => {
                format!(
                    "You've hit your usage limit. Visit https://chatgpt.com/codex/settings/usage to purchase more credits{}",
                    retry_suffix_after_or(self.resets_at.as_ref())
                )
            }
            Some(PlanType::Known(KnownPlan::Enterprise))
            | Some(PlanType::Known(KnownPlan::Edu)) => format!(
                "You've hit your usage limit.{}",
                retry_suffix(self.resets_at.as_ref())
            ),
            Some(PlanType::Unknown(_)) | None => format!(
                "You've hit your usage limit.{}",
                retry_suffix(self.resets_at.as_ref())
            ),
        };

        write!(f, "{message}")
    }
}

fn retry_suffix(resets_at: Option<&DateTime<Utc>>) -> String {
    if let Some(resets_at) = resets_at {
        let formatted = format_retry_timestamp(resets_at);
        format!(" Try again at {formatted}.")
    } else {
        " Try again later.".to_string()
    }
}

fn retry_suffix_after_or(resets_at: Option<&DateTime<Utc>>) -> String {
    if let Some(resets_at) = resets_at {
        let formatted = format_retry_timestamp(resets_at);
        format!(" or try again at {formatted}.")
    } else {
        " or try again later.".to_string()
    }
}

fn format_retry_timestamp(resets_at: &DateTime<Utc>) -> String {
    let local_reset = resets_at.with_timezone(&Local);
    let local_now = Utc::now().with_timezone(&Local);
    if local_reset.date_naive() == local_now.date_naive() {
        local_reset.format("%-I:%M %p").to_string()
    } else {
        let suffix = day_suffix(local_reset.day());
        local_reset
            .format(&format!("%b %-d{suffix}, %Y %-I:%M %p"))
            .to_string()
    }
}

fn day_suffix(day: u32) -> &'static str {
    match day {
        11..=13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd", // codespell:ignore
            3 => "rd",
            _ => "th",
        },
    }
}

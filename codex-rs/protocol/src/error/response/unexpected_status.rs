//! Shows an unexpected provider response within a size limit.

use codex_network_types::RetryAfter;
use http::StatusCode;
use serde::de::DeserializeSeed;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;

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

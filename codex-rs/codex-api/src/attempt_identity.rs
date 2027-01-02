#![deny(clippy::print_stdout, clippy::print_stderr)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponseAttemptIdentity {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
}

/// Identifies where a quota reading was observed, not a debit for this attempt.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    Upgrade,
    Stream,
    Refusal,
}

/// A setup refusal can have a correlation ID without a transport send.
#[derive(Default)]
pub struct QuotaContext {
    pub attempt: Option<ResponseAttemptIdentity>,
    pub account_scope: Option<String>,
}

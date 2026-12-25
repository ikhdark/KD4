//! Owns the out-of-band elicitation lease payloads.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Parameters for `thread/incrementElicitation`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadIncrementElicitationParams {
    /// Thread on which a connection-owned out-of-band elicitation lease should be acquired.
    /// A new request acquires a distinct lease. If the result cannot be recovered,
    /// close the logical connection to release its leases before trying again.
    pub thread_id: String,
    /// Also hold new tool handler admissions until this lease is released.
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub hold_dispatch: bool,
}

/// Response for `thread/incrementElicitation`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadIncrementElicitationResponse {
    /// Server-issued token that uniquely identifies this lease within the connection.
    pub lease_id: String,
    /// Active out-of-band elicitation lease count at acquisition, including the new lease.
    #[schemars(range(min = 1))]
    pub count: i64,
    /// Whether timeout accounting is paused after acquiring the lease.
    pub paused: bool,
}

/// Parameters for `thread/decrementElicitation`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadDecrementElicitationParams {
    /// Thread on which the lease was acquired.
    pub thread_id: String,
    /// `leaseId` returned by the successful increment on this same connection.
    pub lease_id: String,
}

/// Response for `thread/decrementElicitation`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadDecrementElicitationResponse {
    /// Current active out-of-band elicitation lease count after the idempotent release.
    #[schemars(range(min = 0))]
    pub count: i64,
    /// Whether timeout accounting remains paused after releasing the lease.
    pub paused: bool,
}

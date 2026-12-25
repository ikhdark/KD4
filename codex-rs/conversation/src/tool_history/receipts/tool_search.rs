//! Owns the receipt of a tool-search result set.

use serde::Deserialize;
use serde::Serialize;

use super::super::is_sha256_hex;
use super::super::sha256;

pub const TOOL_SEARCH_RECEIPT_VERSION: u8 = 3;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolSearchReceiptV1 {
    pub version: u8,
    pub receipt_id: String,
    pub call_id: String,
    pub status: String,
    pub execution: String,
    pub arguments: serde_json::Value,
    pub result_set_sha256: String,
    pub result_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callable_count: Option<usize>,
    pub omitted_result_count: Option<usize>,
    pub complete: bool,
    pub ordered_tool_identities: Vec<String>,
    pub omitted_identity_count: usize,
}

impl ToolSearchReceiptV1 {
    pub fn is_valid(&self, call_id: &str, status: &str, execution: &str) -> bool {
        ((self.version == 2 && self.callable_count.is_none())
            || (self.version == TOOL_SEARCH_RECEIPT_VERSION && self.callable_count.is_some()))
            && self.call_id == call_id
            && self.status == status
            && self.execution == execution
            && is_sha256_hex(&self.result_set_sha256)
            && self.receipt_id
                == tool_search_receipt_id(
                    call_id,
                    status,
                    execution,
                    &self.arguments,
                    &self.result_set_sha256,
                    self.result_count,
                    self.callable_count,
                    self.omitted_result_count,
                    self.complete,
                    self.omitted_identity_count,
                    &self.ordered_tool_identities,
                )
            && self
                .ordered_tool_identities
                .len()
                .checked_add(self.omitted_identity_count)
                .is_some_and(|count| match self.callable_count {
                    Some(expected) => count == expected,
                    None => count <= self.result_count,
                })
            && (!self.complete
                || (status == codex_tools::CodeModeToolSearchStatus::Completed.as_str()
                    && self.omitted_result_count.unwrap_or(0) == 0))
    }
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::expect_used,
    reason = "receipt identity serializes only strings, integers, booleans and JSON values into an infallible Vec sink; a fallback hash would alias distinct receipts"
)]
pub fn tool_search_receipt_id(
    call_id: &str,
    status: &str,
    execution: &str,
    arguments: &serde_json::Value,
    result_set_sha256: &str,
    result_count: usize,
    callable_count: Option<usize>,
    omitted_result_count: Option<usize>,
    complete: bool,
    omitted_identity_count: usize,
    ordered_tool_identities: &[String],
) -> String {
    // Versioned positional encoding avoids cloning the argument object and
    // every identity into a temporary JSON map on each bounded-prefix trial.
    let semantic_identity = serde_json::to_vec(&(
        call_id,
        status,
        execution,
        arguments,
        result_set_sha256,
        result_count,
        omitted_result_count,
        complete,
        omitted_identity_count,
        ordered_tool_identities,
    ))
    .expect("tool search receipt fields serialize");
    match callable_count {
        None => format!("tsr2-{}", &sha256(&semantic_identity)[..16]),
        Some(count) => {
            let mut bytes = semantic_identity;
            bytes.extend_from_slice(format!(":callables:{count}").as_bytes());
            format!("tsr3-{}", &sha256(&bytes)[..16])
        }
    }
}

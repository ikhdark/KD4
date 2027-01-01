//! Owns which replies go to the wire without a parsed copy.

use serde_json::value::RawValue;
use serde_json::value::to_raw_value;

use crate::ClientResponsePayload;

impl ClientResponsePayload {
    /// The wire JSON of a large read. Other replies return `None` and go through
    /// `to_result`. A type listed here must not emit one key twice, because only
    /// the parsed form merges duplicates.
    pub fn to_raw_result(&self) -> Option<serde_json::Result<Box<RawValue>>> {
        Some(match self {
            Self::ThreadRead(response) => to_raw_value(response),
            Self::ThreadResume(response) => to_raw_value(response),
            Self::ThreadTurnsList(response) => to_raw_value(response),
            Self::ThreadItemsList(response) => to_raw_value(response),
            Self::FsReadFile(response) => to_raw_value(response),
            _ => return None,
        })
    }
}
//! Whether a range read delivered source, in whole or with an exact way to continue.
use serde_json::Value;

pub fn delivered(result: &Value) -> bool {
    if result["complete"] == true {
        return true;
    }
    let cursor = &result["range_recovery"]["arguments"];
    result["file_revision"].as_str().is_some_and(|revision| {
        !revision.is_empty() && cursor["if_file_revision"] == revision
    }) && cursor["selectors"].as_array().is_some_and(|selectors| !selectors.is_empty())
}

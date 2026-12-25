//! Partial source delivery is never a readback or proof of behavior.
use serde_json::Value;

#[derive(Debug, PartialEq, Eq)]
pub enum Coverage<'a> {
    Refused,
    Partial,
    Selected,
    Original(&'a str),
}

impl<'a> Coverage<'a> {
    pub fn delivered(&self) -> bool {
        !matches!(self, Self::Refused)
    }
    pub fn readback(&self) -> Option<&'a str> {
        match self {
            Self::Original(hash) => Some(*hash),
            _ => None,
        }
    }
}

pub fn coverage(result: &Value, valid_rows: bool, primary: bool) -> Coverage<'_> {
    if !valid_rows {
        return Coverage::Refused;
    }
    if result["complete"] == true {
        if primary
            && result["file_complete"] == true
            && let Some(hash) = result["readback_sha256"].as_str()
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Coverage::Original(hash);
        }
        return Coverage::Selected;
    }
    let cursor = &result["range_recovery"]["arguments"];
    if let Some(revision) = result["file_revision"].as_str()
        && !revision.is_empty()
        && cursor["if_file_revision"] == revision
        && cursor["selectors"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    {
        return Coverage::Partial;
    }
    Coverage::Refused
}

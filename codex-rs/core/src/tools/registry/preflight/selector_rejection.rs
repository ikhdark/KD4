//! Owns the wording of a rejected read selector.

use serde_json::Value;

pub(super) const SELECTOR_DIAGNOSTIC: &str =
    "native error retains the full schema diagnostic in tool_failure.details.selector_branches.";

// Diagnose the relocation only if it is the sole issue in the advertised
// shape and the relocated arguments pass the native parser. Never run them.
pub(super) fn misplaced_read_file_encoding(value: &Value) -> Option<String> {
    if value.get("encoding").is_some() {
        return None;
    }
    let mut misplaced = None;
    for (index, selector) in value.get("selectors")?.as_array()?.iter().enumerate() {
        if let Some(encoding) = selector.get("encoding") {
            if misplaced.is_some()
                || selector["kind"] != "bytes"
                || !matches!(encoding.as_str(), Some("hex" | "base64"))
            {
                return None;
            }
            misplaced = Some(index);
        }
    }
    let index = misplaced?;
    let mut corrected = value.clone();
    let encoding = corrected["selectors"][index].as_object_mut()?.remove("encoding")?;
    corrected["encoding"] = encoding;
    crate::tools::handlers::validate_read_file_arguments(&corrected.to_string()).ok()?;
    Some(format!("/selectors/{index}/encoding"))
}

// A misplaced inventory filter is not a malformed data projection. Offer a
// relocation only for this unambiguous envelope and a valid filter; keep the
// general diagnostic for unrelated errors, siblings and invalid filters.
pub(super) fn misplaced_resume_filter(value: &Value) -> bool {
    if value["path"] != crate::session::resume_inventory::LOCATOR
        || value.as_object().is_none_or(|args| args.len() != 2)
    {
        return false;
    }
    let Some([selector]) = value["selectors"].as_array().map(Vec::as_slice) else {
        return false;
    };
    selector["kind"] == "structured"
        && selector.as_object().is_some_and(|fields| fields.len() == 2)
        && selector.get("resume_filter").is_some_and(|filter| {
            use serde::Deserialize;
            crate::session::resume_inventory::ResumeInventoryFilter::deserialize(filter)
                .is_ok_and(|filter| filter.validate().is_ok())
        })
}

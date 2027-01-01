//! Keeps a patch receipt from listing one broken use twice.

use codex_code_graph::queries::stale_uses::StaleReason;
use serde_json::Value;
use serde_json::json;

use super::STALE_USES;
use crate::tools::source_graph::UNRESOLVED_NAMES;

/// The check for undeclared Rust names finds most removed names and left-out fields too.
/// Where it names the same place, its row stands for both. Where it found nothing, had no
/// time or does not apply, the stale uses stay.
pub(crate) fn drop_rows_reported_as_undeclared(diagnostics: &mut Vec<Value>) {
    let undeclared: Vec<String> = diagnostics
        .iter()
        .filter(|row| row["kind"] == UNRESOLVED_NAMES)
        .flat_map(|row| row["missing"].as_array().into_iter().flatten())
        .flat_map(|missing| missing["at"].as_array().into_iter().flatten())
        .filter_map(|place| Some(place.as_str()?.to_owned()))
        .collect();
    // A call with the wrong number of arguments still names something that exists.
    let other_problem = json!(StaleReason::ArgumentCount);
    diagnostics.retain(|row| {
        let covered = || {
            let mut sites = row["sites"].as_array().into_iter().flatten().filter_map(Value::as_str);
            sites.any(|site| undeclared.iter().any(|place| is_same_place(site, place)))
        };
        row["kind"] != STALE_USES || row["reason"] == other_problem || !covered()
    });
}

/// `site` is `path:line in symbol` below the repository, `place` is `path:line` below the
/// Cargo workspace. Either folder can hold the other.
fn is_same_place(site: &str, place: &str) -> bool {
    let site = site.split_once(" in ").map_or(site, |(site, _)| site);
    let ends = |long: &str, short: &str| {
        long.strip_suffix(short).is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
    };
    ends(site, place) || ends(place, site)
}
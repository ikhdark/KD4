//! Owns the signs of missing records in a structured report.

use sha2::Digest;
use sha2::Sha256;

use crate::workload::*;
use crate::workload::coverage::count;

/// Structured output produced through ordinary execution can expose gaps
/// even when no paired run was requested. Never promote it to a verdict.
pub(crate) fn has_population_gap(command: &[String], bytes: &[u8]) -> bool {
    let Some((program, args)) = command.split_first() else {
        return false;
    };
    if !matches!(bytes.trim_ascii_start().first(), Some(b'{' | b'['))
        || crate::assurance::check_only(program, args)
    {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if ![
        "\"required\"",
        "\"expected\"",
        "\"total\"",
        "\"workers\"",
        "\"records\"",
        "\"threads\"",
        "\"cases\"",
        "\"starts\"",
        "\"dispatches\"",
        "\"tool_calls\"",
        "\"missing_joins\"",
        "\"unmatched_calls\"",
        "\"missing_results\"",
        "\"missing_workers\"",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let mut gaps = Vec::new();
    discover(&value, "", &mut BTreeSet::new(), &mut gaps, None);
    !gaps.is_empty()
}

// A common unrelated failure must never qualify two different trigger cases.
// Explicitly anticipated negative controls remain valid.
pub(super) fn discover(
    v: &Value,
    path: &str,
    errors: &mut BTreeSet<String>,
    misses: &mut Vec<Value>,
    c: Option<&Case>,
) {
    let anticipated = |key: &str, value: &Value| {
        c.is_some_and(|case| !case.control && case.observe.get(key) == Some(value))
    };
    if let Some(items) = v.as_array() {
        for (i, val) in items.iter().enumerate() {
            discover(val, &format!("{path}/{i}"), errors, misses, c);
        }
    }
    let Some(map) = v.as_object() else { return };
    // Positive source populations with no extracted observations require an
    // explicit negative control. Matching two empty extractions isn't coverage.
    for (population, extracted) in [
        ("workers", "calls"),
        ("workers", "timelines"),
        ("threads", "commands"),
        ("records", "extracted"),
        ("cases", "loaded"),
    ] {
        if map.get(population).and_then(count).is_some_and(|n| n > 0)
            && map.get(extracted).and_then(count) == Some(0)
            && !anticipated(&format!("{path}/{extracted}"), &v[extracted])
        {
            misses.push(json!({"reason":"empty_extraction","pointer":format!("{path}/{extracted}"),"population":population}));
        }
    }
    // Counts can match despite a duplicate completion masking a missing
    // one. Compare exact, typed identities when both lanes supply them.
    for (before, after) in [
        ("starts", "completions"),
        ("dispatches", "results"),
        ("tool_calls", "tool_results"),
    ] {
        let (Some(left), Some(right)) = (map.get(before), map.get(after)) else {
            continue;
        };
        if anticipated(&format!("{path}/{after}"), right) {
            continue;
        }
        if let (Some(a), Some(b)) = (count(left), count(right))
            && (a != b || inconsistent_pairs(left, right))
        {
            misses.push(json!({"reason":"unmatched_lifecycle","pointer":path,"from":before,"to":after,"started":a,"completed":b}));
        }
    }
    for (name, value) in map {
        let sub = format!("{path}/{}", name.replace('~', "~0").replace('/', "~1"));
        if !anticipated(&sub, value) {
            if matches!(
                name.as_str(),
                "error"
                    | "errors"
                    | "failure"
                    | "failures"
                    | "gaps"
                    | "dispatch_gaps"
                    | "diagnostic"
                    | "diagnostics"
            ) && !(value.is_null()
                || value.as_bool() == Some(false)
                || count(value) == Some(0)
                || value.as_str() == Some(""))
            {
                errors.insert(hex::encode(Sha256::digest(value.to_string())));
            }
            if matches!(name.as_str(), "partial" | "truncated" | "incomplete") && value == true
                || name == "complete" && value == false
                || matches!(
                    name.as_str(),
                    "missing_joins" | "unmatched_calls" | "missing_results" | "missing_workers"
                ) && count(value).is_some_and(|n| n > 0)
            {
                misses.push(json!({"reason":"partial_evidence","pointer":sub}));
            }
        }
        if matches!(name.as_str(), "expected" | "required" | "total") {
            let Some(needed) = value.as_u64().filter(|n| *n > 0) else {
                continue;
            };
            for key in [
                "observed",
                "matched",
                "covered",
                "loaded",
                "processed",
                "executed",
            ] {
                if let Some(actual) = map.get(key).and_then(count).filter(|n| *n < needed) {
                    let ptr = format!("{path}/{key}");
                    if !anticipated(&ptr, &v[key]) {
                        misses.push(json!({"reason":"short_population","pointer":ptr,"expected":needed,"actual":actual}));
                    }
                }
            }
        }
        discover(value, &sub, errors, misses, c);
    }
}

fn inconsistent_pairs(left: &Value, right: &Value) -> bool {
    let (Some(a), Some(b)) = (left.as_array(), right.as_array()) else {
        return false;
    };
    if a.is_empty() {
        return false;
    }
    for key in ["execution_id", "call_id", "attempt_id", "id"] {
        if !a
            .iter()
            .chain(b)
            .all(|v| v[key].is_string() || v[key].is_number())
        {
            continue;
        }
        let scope =
            ["source", "thread", "turn"].map(|k| a.iter().chain(b).all(|r| !r[k].is_null()));
        let identities = |lane: &[Value]| {
            lane.iter()
                .map(|row| {
                    let mut parts = vec![&row[key]];
                    for (field, known) in ["source", "thread", "turn"].into_iter().zip(scope) {
                        if known {
                            parts.push(&row[field]);
                        }
                    }
                    json!(parts).to_string()
                })
                .collect::<BTreeSet<_>>()
        };
        let starts = identities(a);
        return starts.len() != a.len() || starts != identities(b);
    }
    false
}

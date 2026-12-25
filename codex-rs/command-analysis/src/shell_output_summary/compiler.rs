//! Structured compiler diagnostics and recovery coordinates for producer-owned streams.

use std::collections::BTreeSet;
use std::hash::BuildHasher;

use super::MAX_DIAGNOSTIC_GROUPS;
use super::SUMMARY_MAX_BYTES;
use super::summarize_oversized_line;

const BUILD_RECEIPT_PROJECTION: &str =
    "Recognized clean Cargo build records only; not evidence that tests ran. Recover exact records from the retained output.";
const DIAGNOSTICS_PROJECTION: &str =
    "Redundant rendered text, code explanations and build artifacts omitted. Identical bodies share bounded occurrences; occurrence_count includes unlisted_occurrences, recoverable through occurrence_recovery_selector. details_omitted marks abbreviated prose/excerpts or omitted children without locations or fixes. Omitted whole diagnostics may include locations and fixes; recover them with recovery_selector against the retained aggregate bytes.";
const ABORT_SUMMARY_OPENING: &str = "aborting due to ";

struct CompilerSourceLine<'a> {
    text: &'a str,
    recovery_range: Option<(usize, usize)>,
    compacted_fingerprint: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiagnosticLevel {
    Error,
    Warning,
    Other,
}

impl DiagnosticLevel {
    fn of(diagnostic: &serde_json::Value) -> Option<Self> {
        Some(match diagnostic["level"].as_str()? {
            "error" | "fatal" => Self::Error,
            "warning" => Self::Warning,
            _ => Self::Other,
        })
    }
}

pub(super) fn structured_compiler_summary_with_streams(
    output: &str,
    exit_code: i32,
    timed_out: bool,
    token_limit: Option<usize>,
    streams: Option<(&str, &str)>,
) -> Option<String> {
    // Native rustc writes diagnostic JSON to stderr; Cargo wraps it on stdout.
    // Only switch for an empty stdout and a native diagnostic marker. Mixed
    // commands retain the conservative stdout/independent-stderr path below.
    let (compiler_output, stderr, diagnostic_stream) = match streams {
        Some(("", stderr))
            if stderr
                .lines()
                .find(|line| !line.trim().is_empty())
                .is_some_and(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .is_ok_and(|record| record["$message_type"] == "diagnostic")
                }) =>
        {
            (stderr, None, "stderr")
        }
        Some((stdout, stderr)) => (stdout, Some(stderr), "stdout"),
        None => (output, None, "aggregated"),
    };
    // Only retained groups and the current candidate own line references.
    // Stream coordinates are not aggregate coordinates: resolve a retained
    // line against the aggregate once, preserving its existing first-match
    // semantics and whole-artifact fallback when no match is established.
    let source_lines = std::cell::RefCell::new(std::collections::BTreeMap::<
        usize, CompilerSourceLine<'_>
    >::new());
    let recovery_selector = |source_line: usize| {
        let mut lines = source_lines.borrow_mut();
        let range = lines.get_mut(&source_line).map(|line| {
            *line.recovery_range.get_or_insert_with(|| output.find(line.text)
                .map(|start| (start, start + line.text.len())).unwrap_or((0, output.len())))
        }).unwrap_or((0, output.len()));
        serde_json::json!({"kind":"bytes", "start":range.0, "end":range.1})
    };
    let forget_source = |item: &serde_json::Value| {
        if let Some(line) = item["source_line"].as_u64() {
            source_lines.borrow_mut().remove(&(line as usize));
        }
    };
    // Independently bound stderr instead of disabling structured stdout
    // diagnostics. Every abbreviation has recovery against canonical aggregate
    // bytes; stream offsets must never be used as aggregate offsets.
    let mut stderr_preview = stderr
        .map(|text| summarize_oversized_line(text, SUMMARY_MAX_BYTES / 4));
    let mut diagnostics: Vec<serde_json::Value> = Vec::new();
    // A bounded directory of evicted groups, not another diagnostic body.
    // Build selectors only for these few omissions against canonical bytes.
    let mut omitted_groups = Vec::new();
    let record_omission = |groups: &mut Vec<serde_json::Value>, item: &serde_json::Value| {
        if groups.len() == 8 {
            return;
        }
        let Some(line) = item["source_line"].as_u64() else {
            return;
        };
        let mut group = serde_json::json!({"source_line":line,
            "occurrence_count":item["occurrence_count"].as_u64().unwrap_or(1),
            "recovery_selector":recovery_selector(line as usize)});
        if let Some(package) = item["package_id"].as_str().filter(|id| id.len() <= 512) {
            group["package_id"] = package.into();
        }
        if let Some(span) = item["diagnostic"]["spans"].as_array().and_then(|spans| {
            spans
                .iter()
                .find(|span| span["is_primary"] == true)
                .or_else(|| spans.first())
        }) && let Some(file) = span["file_name"].as_str().filter(|file| file.len() <= 256)
            && let Some(line) = span["line_start"].as_u64()
        {
            group["location"] = serde_json::json!({"file":file, "line":line});
        }
        groups.push(group);
    };
    let evict = |item: serde_json::Value,
                 groups: &mut Vec<serde_json::Value>,
                 omitted: &mut usize,
                 omitted_group_count: &mut usize| {
        record_omission(groups, &item);
        forget_source(&item);
        *omitted += item["occurrence_count"].as_u64().unwrap_or(1) as usize;
        *omitted_group_count += 1;
    };
    // Evict the latest lowest-priority complete group. This keeps actionable
    // errors ahead of warning floods and preserves source order within ties.
    let lowest_priority_index = |diagnostics: &[serde_json::Value]| {
        diagnostics
            .iter()
            .enumerate()
            .max_by_key(|(index, item)| {
                let diagnostic = &item["diagnostic"];
                let summary = diagnostic["message"]
                    .as_str()
                    .is_some_and(|message| message.starts_with(ABORT_SUMMARY_OPENING));
                let priority = match DiagnosticLevel::of(diagnostic) {
                    Some(DiagnosticLevel::Error) if !summary => 0,
                    Some(DiagnosticLevel::Warning) => 1,
                    Some(DiagnosticLevel::Other | DiagnosticLevel::Error) | None => 2,
                };
                (priority, *index)
            })
            .map(|(index, _)| index)
    };
    let diagnostic_hasher = std::hash::RandomState::new();
    let mut text_lines = Vec::new();
    let mut text_bytes = 0usize;
    let mut total = 0usize;
    let mut records = 0usize;
    let mut omitted = 0usize;
    let mut omitted_group_count = 0usize;
    let mut errors = 0usize;
    let mut warnings = 0usize;
    let mut build_success = None;
    let mut artifact_count = 0usize;
    let mut build_script_count = 0usize;
    let mut build_finished_last = false;
    let mut build_targets = BTreeSet::new();
    for (index, line) in compiler_output.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if !line.trim_start().starts_with('{') {
            text_bytes = text_bytes.saturating_add(line.len());
            if text_bytes > SUMMARY_MAX_BYTES / 4 {
                return None;
            }
            text_lines.push(serde_json::json!({"source_line": index + 1, "text": line}));
            continue;
        }
        let mut record: serde_json::Value = serde_json::from_str(line).ok()?;
        records += 1;
        build_finished_last = record["reason"] == "build-finished";
        // Relative diagnostic spans belong to a Cargo package/target. These
        // already-parsed discriminators must survive removal of the envelope.
        let mut package_id = None;
        let mut target = None;
        let diagnostic = match record["reason"].as_str() {
            Some("compiler-message") => {
                let object = record.as_object_mut()?;
                package_id = object.remove("package_id");
                target = object.remove("target").and_then(|mut value| {
                    value
                        .as_object_mut()?
                        .retain(|key, _| matches!(key.as_str(), "name" | "kind" | "src_path"));
                    Some(value)
                });
                object.get_mut("message")?
            }
            Some("compiler-artifact") => {
                artifact_count += 1;
                if let Some(name) = record["target"]["name"].as_str().filter(|name| name.len() <= 256)
                    && build_targets.len() < 16
                {
                    build_targets.insert(name.to_string());
                }
                continue;
            }
            Some("build-script-executed") => {
                build_script_count += 1;
                continue;
            }
            Some("build-finished") => {
                // A later success cannot erase an earlier failed build.
                let success = record["success"].as_bool()?;
                build_success = Some(build_success.unwrap_or(true) && success);
                continue;
            }
            None if record["$message_type"] == "diagnostic" => &mut record,
            _ => return None,
        };
        let level = DiagnosticLevel::of(diagnostic)?;
        let message = diagnostic["message"].as_str()?;
        let is_abort_summary = message.starts_with(ABORT_SUMMARY_OPENING)
            && (message.contains(" previous error") || message.contains(" previous warning"))
            && diagnostic["spans"].as_array().is_some_and(Vec::is_empty);
        errors += usize::from(level == DiagnosticLevel::Error && !is_abort_summary);
        warnings += usize::from(level == DiagnosticLevel::Warning);
        diagnostic["spans"].as_array()?;
        diagnostic["children"].as_array()?;
        total += 1;
        // Keep locations, source excerpts, children and fix suggestions exact.
        // Only redundant rendered prose and the general error-code manual go.
        strip_compiler_diagnostic_redundancy(diagnostic)?;
        let mut item = serde_json::json!({"source_line": index + 1});
        item["diagnostic"] = std::mem::take(diagnostic);
        if let Some(package_id) = package_id {
            item["package_id"] = package_id;
        }
        if let Some(target) = target {
            item["target"] = target;
        }
        let mut fingerprint = None;
        source_lines.borrow_mut().insert(
            index + 1,
            CompilerSourceLine {
                text: line,
                recovery_range: None,
                compacted_fingerprint: None,
            },
        );
        // Factor only identical normalized bodies. A compacted group uses a
        // fingerprint to find candidates, then checks the original body so a
        // hash collision or hidden differing span/child never merges evidence.
        if let Some(group) = diagnostics.iter_mut().find(|group| {
            let candidate = &item["diagnostic"];
            if group["details_omitted"] != true {
                return group["diagnostic"] == *candidate;
            }
            let Some(source_line) = group["source_line"].as_u64() else {
                return false;
            };
            let fingerprint =
                *fingerprint.get_or_insert_with(|| diagnostic_hasher.hash_one(candidate));
            source_lines
                .borrow()
                .get(&(source_line as usize))
                .is_some_and(|original| {
                    original.compacted_fingerprint == Some(fingerprint)
                        && (original.text == line
                            || compiler_source_body_matches(original.text, candidate))
                })
        }) {
            let occurrence = |item: &serde_json::Value| serde_json::json!({
                "source_line": item["source_line"],
                "package_id": item["package_id"],
                "target": item["target"],
                "recovery_selector": recovery_selector(item["source_line"].as_u64().unwrap_or(1) as usize),
            });
            let count = group["occurrence_count"].as_u64().unwrap_or(1) + 1;
            if group.get("occurrences").is_none() {
                group["occurrences"] = serde_json::json!([occurrence(group)]);
            }
            let occurrences = group["occurrences"].as_array_mut()?;
            if occurrences.len() < 16 {
                occurrences.push(occurrence(&item));
            }
            let omitted_occurrences = count - occurrences.len() as u64;
            group["occurrence_count"] = count.into();
            group["unlisted_occurrences"] = omitted_occurrences.into();
            if omitted_occurrences > 0 {
                group["occurrence_recovery_selector"] = serde_json::json!({
                    "kind":"bytes", "start":0, "end":output.len(),
                });
            }
            forget_source(&item);
            continue;
        }
        if item.to_string().len() > SUMMARY_MAX_BYTES / 2 {
            let fingerprint =
                fingerprint.unwrap_or_else(|| diagnostic_hasher.hash_one(&item["diagnostic"]));
            if compact_compiler_diagnostic(&mut item["diagnostic"]) {
                item["details_omitted"] = true.into();
                source_lines
                    .borrow_mut()
                    .get_mut(&(index + 1))?
                    .compacted_fingerprint = Some(fingerprint);
            }
        }
        diagnostics.push(item);
        if diagnostics.len() > MAX_DIAGNOSTIC_GROUPS {
            let removed = diagnostics.remove(lowest_priority_index(&diagnostics)?);
            evict(removed, &mut omitted_groups, &mut omitted, &mut omitted_group_count);
        }
    }
    let original_lines = output.lines().count();
    for item in &mut diagnostics {
        if item["details_omitted"] == true {
            item["recovery_selector"] = recovery_selector(item["source_line"].as_u64()? as usize);
        }
    }
    if total == 0 {
        if !build_finished_last || build_success != Some(true) || exit_code != 0 || timed_out
            || !text_lines.is_empty() || stderr.is_some_and(|text| !text.is_empty())
        {
            return None;
        }
        let summary = serde_json::json!({
            "format": "compiler_build_receipt", "exit_code": exit_code,
            "build_success": true, "test_execution": "not_established",
            "records": records, "artifact_count": artifact_count,
            "build_script_count": build_script_count, "target_sample": build_targets,
            "target_sample_limit": 16, "original_lines": original_lines,
            "original_bytes": output.len(), "diagnostic_stream": diagnostic_stream,
            "projection": BUILD_RECEIPT_PROJECTION,
            "recovery_selector": {"kind":"bytes", "start":0, "end":output.len()},
        }).to_string();
        return (summary.len() < output.len() && summary.len() <= SUMMARY_MAX_BYTES
            && token_limit.is_none_or(|limit| !codex_utils_string::approx_token_count_exceeds(&summary, limit)))
            .then_some(summary);
    }
    let max_bytes = token_limit.map_or(SUMMARY_MAX_BYTES, |limit| {
        SUMMARY_MAX_BYTES.min(codex_utils_string::approx_bytes_for_tokens(limit))
    });
    loop {
        let diagnostics_complete = omitted == 0
            && diagnostics.iter().all(|item| {
                item["details_omitted"] != true
                    && item["unlisted_occurrences"].as_u64().unwrap_or(0) == 0
            });
        let mut envelope = serde_json::json!({
            "format": "compiler_diagnostics",
            "exit_code": exit_code,
            "timed_out": timed_out,
            "build_success": build_success,
            "original_lines": original_lines,
            "original_bytes": output.len(),
            "records": records,
            "diagnostic_count": total,
            "error_count": errors,
            "warning_count": warnings,
            "omitted_diagnostics": omitted,
            "diagnostics_complete": diagnostics_complete,
            "text_lines": text_lines,
            "diagnostic_stream": diagnostic_stream,
            "stderr": stderr_preview,
            "stderr_original_bytes": stderr.map(str::len),
            "stderr_complete": stderr.map(|text| stderr_preview.as_deref() == Some(text)),
            "stderr_recovery_selector": stderr.filter(|text| stderr_preview.as_deref() != Some(*text))
                .map(|_| serde_json::json!({"kind":"bytes", "start":0, "end":output.len()})),
            "projection": DIAGNOSTICS_PROJECTION,
            "recovery_selector": (omitted > 0).then(|| serde_json::json!({"kind":"bytes", "start":0, "end":output.len()})),
            "diagnostics": null,
        });
        // Serialize the retained tree without cloning every span and child on
        // each budget retry, then restore ownership for possible compaction.
        envelope["diagnostics"] = std::mem::take(&mut diagnostics).into();
        let mut summary_bytes = Vec::with_capacity(output.len().min(1_024));
        serde_json::to_writer(&mut summary_bytes, &envelope).ok()?;
        let mut summary = String::from_utf8(summary_bytes).ok()?;
        diagnostics = std::mem::take(envelope["diagnostics"].as_array_mut()?);
        if summary.len() <= max_bytes {
            // Spend spare space only: selectors never evict an actionable
            // diagnostic, enlarge the budget, or replace whole-log recovery.
            while !omitted_groups.is_empty() {
                let extra = serde_json::json!({"omitted_diagnostic_groups":omitted_groups,
                    "unlisted_omitted_diagnostic_groups":omitted_group_count - omitted_groups.len()})
                .to_string();
                let candidate = format!("{},{}", &summary[..summary.len() - 1], &extra[1..]);
                if candidate.len() <= max_bytes {
                    summary = candidate;
                    break;
                }
                omitted_groups.pop();
            }
            return (summary.len() < output.len()).then_some(summary);
        }
        // Advisory stderr yields before any actionable compiler diagnostic.
        // Keep an explicit recovery receipt even when only an empty preview fits.
        if let Some(preview) = stderr_preview.as_ref().filter(|text| !text.is_empty()) {
            stderr_preview = stderr
                .map(|text| summarize_oversized_line(text, (preview.len() / 2).min(1_024)));
            continue;
        }
        // Optional provenance detail yields before any distinct diagnostic,
        // in the same last-group/last-occurrence order. Fit this entire phase
        // from exact JSON fragment sizes before serializing the envelope again.
        // The first removal also turns `diagnostics_complete` from true
        // to false (+1 JSON byte) if no details have been omitted yet.
        if fit_compiler_occurrences(
            &mut diagnostics,
            summary.len() + usize::from(diagnostics_complete),
            max_bytes,
            output.len(),
        )? {
            continue;
        }
        let index = lowest_priority_index(&diagnostics)?;
        let item = &mut diagnostics[index];
        // Warnings/notes yield before actionable error detail. Once only errors
        // remain, shed bulky excerpts before evicting their locations and fixes.
        if DiagnosticLevel::of(&item["diagnostic"]) == Some(DiagnosticLevel::Error)
            && compact_compiler_diagnostic(&mut item["diagnostic"])
        {
            item["details_omitted"] = true.into();
            item["recovery_selector"] = recovery_selector(item["source_line"].as_u64()? as usize);
            continue;
        }
        let removed = diagnostics.remove(index);
        evict(removed, &mut omitted_groups, &mut omitted, &mut omitted_group_count);
    }
}

fn strip_compiler_diagnostic_redundancy(diagnostic: &mut serde_json::Value) -> Option<()> {
    diagnostic.as_object_mut()?.remove("rendered");
    if let Some(code) = diagnostic
        .get_mut("code")
        .and_then(serde_json::Value::as_object_mut)
    {
        code.remove("explanation");
    }
    Some(())
}

fn compiler_source_body_matches(line: &str, candidate: &serde_json::Value) -> bool {
    let Ok(mut record) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    let diagnostic = if record["reason"] == "compiler-message" {
        &mut record["message"]
    } else {
        &mut record
    };
    strip_compiler_diagnostic_redundancy(diagnostic).is_some() && *diagnostic == *candidate
}

/// Price only changing fields. The lead occurrence stays listed; every removed
/// array member therefore saves exactly its serialized length plus one comma.
fn fit_compiler_occurrences(
    diagnostics: &mut [serde_json::Value],
    mut serialized_bytes: usize,
    max_bytes: usize,
    output_bytes: usize,
) -> Option<bool> {
    let mut changed = false;
    let decimal_bytes = |count: u64| count.checked_ilog10().unwrap_or(0) as usize + 1;
    for group in diagnostics.iter_mut().rev() {
        if !group["occurrences"]
            .as_array()
            .is_some_and(|items| items.len() > 1)
        {
            continue;
        }
        changed = true;
        if group.get("occurrence_recovery_selector").is_none() {
            let selector = serde_json::json!({"kind":"bytes", "start":0, "end":output_bytes});
            serialized_bytes +=
                ",\"occurrence_recovery_selector\":".len() + selector.to_string().len();
            group["occurrence_recovery_selector"] = selector;
        }
        let count = group["occurrence_count"].as_u64()?;
        let mut unlisted = group["unlisted_occurrences"].as_u64()?;
        let occurrences = group["occurrences"].as_array_mut()?;
        while occurrences.len() > 1 {
            let removed = occurrences.pop()?;
            serialized_bytes -= removed.to_string().len() + 1;
            let next_unlisted = count - occurrences.len() as u64;
            serialized_bytes += decimal_bytes(next_unlisted) - decimal_bytes(unlisted);
            unlisted = next_unlisted;
            if serialized_bytes <= max_bytes {
                break;
            }
        }
        group["unlisted_occurrences"] = unlisted.into();
        if serialized_bytes <= max_bytes {
            break;
        }
    }
    Some(changed)
}

/// Drop source excerpts (not span coordinates, labels, or fixes) and bound long
/// diagnostic prose. The canonical compiler output remains the recovery owner.
fn compact_compiler_diagnostic(diagnostic: &mut serde_json::Value) -> bool {
    let mut changed = false;
    if let Some(message) = diagnostic.get_mut("message")
        && let Some(text) = message.as_str()
        && text.len() > 1_024
    {
        *message = summarize_oversized_line(text, 1_024).into_owned().into();
        changed = true;
    }
    if let Some(spans) = diagnostic
        .get_mut("spans")
        .and_then(serde_json::Value::as_array_mut)
    {
        for span in spans {
            changed |= compact_compiler_span(span);
        }
    }
    if let Some(children) = diagnostic
        .get_mut("children")
        .and_then(serde_json::Value::as_array_mut)
    {
        for child in children {
            changed |= compact_compiler_diagnostic(child);
        }
    }
    if diagnostic["children"]
        .as_array()
        .is_some_and(|children| !children.is_empty())
        && diagnostic.to_string().len() > SUMMARY_MAX_BYTES / 2
        && let Some(children) = diagnostic
            .get_mut("children")
            .and_then(serde_json::Value::as_array_mut)
        && !children.is_empty()
    {
        let before = children.len();
        children.retain(compiler_diagnostic_has_locations);
        changed |= children.len() != before;
    }
    changed
}

fn compact_compiler_span(span: &mut serde_json::Value) -> bool {
    let Some(span) = span.as_object_mut() else {
        return false;
    };
    let mut changed = span.remove("text").is_some();
    if let Some(expansion) = span
        .get_mut("expansion")
        .and_then(serde_json::Value::as_object_mut)
    {
        // Expansion spans identify the invocation and definition, not merely
        // generated source. Bound prose while preserving that location chain.
        if let Some(name) = expansion.get_mut("macro_decl_name")
            && let Some(text) = name.as_str().filter(|text| text.len() > 256)
        {
            *name = summarize_oversized_line(text, 256).into_owned().into();
            changed = true;
        }
        for key in ["span", "def_site_span"] {
            if let Some(span) = expansion.get_mut(key) {
                changed |= compact_compiler_span(span);
            }
        }
    }
    changed
}

fn compiler_diagnostic_has_locations(diagnostic: &serde_json::Value) -> bool {
    diagnostic["spans"]
        .as_array()
        .is_some_and(|spans| !spans.is_empty())
        || diagnostic["children"]
            .as_array()
            .is_some_and(|children| children.iter().any(compiler_diagnostic_has_locations))
}

use crate::validation::ValidationClassification;
use crate::validation::classify_validation_script;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::hash::BuildHasher;

const DEFAULT_SUMMARY_AFTER_BYTES: usize = 48 * 1024;
const DEFAULT_SUMMARY_AFTER_LINES: usize = 600;
const VALIDATION_SUCCESS_SUMMARY_AFTER_LINES: usize = 80;
const SUMMARY_MAX_BYTES: usize = 32 * 1024;
const SUMMARY_MAX_LINES: usize = 240;
// Reserve room for the retention counts and an explicit cap marker.
const SUMMARY_FOOTER_BYTES: usize = 128;
const SUMMARY_FOOTER_LINES: usize = 3;
const SUCCESS_HEAD_LINES: usize = 24;
const SUCCESS_TAIL_LINES: usize = 64;
const VALIDATION_SUCCESS_TAIL_LINES: usize = 16;
const FAILURE_TAIL_LINES: usize = 140;
/// A successful output this short exceeds its budget through long lines, not
/// many lines: keep every line and abbreviate the long ones instead of ranking
/// an excerpt that sends the model back to re-read the omitted lines.
const COMPLETE_SUCCESS_MAX_LINES: usize = 160;
/// Narrowest per-line excerpt used before whole lines are omitted.
const MIN_COMPLETE_LINE_BYTES: usize = 240;
pub const FOCUS_CONTEXT_LINES: usize = 3;
// Keep the selected ranges below the summary line ceiling even when every
// match is disjoint and receives the full context window. This leaves room for
// the failure tail, final statuses, separators, and summary metadata.
const MAX_FOCUS_MATCHES: usize = 8;
const MAX_STATUS_MATCHES: usize = 8;

#[derive(Debug, Clone, Copy)]
pub struct ShellOutputSummaryOptions<'a> {
    pub enabled: bool,
    /// Summarize when output exceeds the actual projection budget, including
    /// outputs below the default large-output threshold.
    pub applied_token_limit: Option<usize>,
    /// Optional command text may classify output shape, such as validation/build
    /// output. Do not add extra plumbing just to carry this value.
    pub command_text: Option<&'a str>,
}


/// Model text plus recovery coordinates owned by the summary producer.
pub struct ShellOutputSummary {
    pub text: String,
    pub first_omitted_line_range: Option<(usize, usize)>,
    /// Prefer this over an unselected head when recovering a diagnostic excerpt.
    pub first_omitted_diagnostic_group: Option<(usize, usize)>,
    pub is_ranked_excerpt: bool,
    pub is_structured: bool,
}

pub fn summarize_shell_output_for_model_with_streams(
    output: &str,
    exit_code: i32,
    timed_out: bool,
    options: ShellOutputSummaryOptions<'_>,
    streams: Option<(&str, &str)>,
) -> Option<String> {
    summarize_shell_output_with_source(output, exit_code, timed_out, options, streams)
        .map(|summary| summary.text)
}

/// `streams` must be complete, producer-owned stdout/stderr for this output,
/// not a cumulative snapshot paired with a later polling chunk.
pub fn summarize_shell_output_with_source(
    output: &str,
    exit_code: i32,
    timed_out: bool,
    options: ShellOutputSummaryOptions<'_>,
    streams: Option<(&str, &str)>,
) -> Option<ShellOutputSummary> {
    if !options.enabled {
        return None;
    }
    let exceeds_token_budget = options
        .applied_token_limit
        .is_some_and(|limit| codex_utils_string::approx_token_count_exceeds(output, limit));
    // Below even the smaller success threshold, avoid parsing a command whose
    // output cannot need a summary. This is the common short-command path.
    if !exceeds_token_budget
        && output.len() <= DEFAULT_SUMMARY_AFTER_BYTES
        && output
            .lines()
            .take(VALIDATION_SUCCESS_SUMMARY_AFTER_LINES)
            .count()
            < VALIDATION_SUCCESS_SUMMARY_AFTER_LINES
    {
        return None;
    }
    let failed = timed_out || exit_code != 0;
    let validation = options.command_text.is_some_and(|command| {
        matches!(
            classify_validation_script(command),
            ValidationClassification::Validation { leaves, .. } if !leaves.is_empty()
        )
    });
    let summary_after_lines = if validation && !failed {
        VALIDATION_SUCCESS_SUMMARY_AFTER_LINES
    } else {
        DEFAULT_SUMMARY_AFTER_LINES
    };
    if !exceeds_token_budget
        && output.len() <= DEFAULT_SUMMARY_AFTER_BYTES
        && output.lines().take(summary_after_lines).count() < summary_after_lines
    {
        return None;
    }
    if options.command_text.is_some_and(|command| {
        is_read_only_command(command)
            || powershell_command_segments(command).is_some_and(|segments| {
                segments.into_iter().any(|segment| {
                    // A reader inside control flow keeps its block's closers, and
                    // its operand can be a loop variable that the read-only parser
                    // cannot bind in isolation. Neither changes what it prints.
                    let segment = segment
                        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '}' | ')'));
                    if source_read_output_budget(segment).is_some() {
                        return true;
                    }
                    let is_variable = |word: &str| {
                        word.strip_prefix('$').is_some_and(|name| {
                            !name.is_empty()
                                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                        })
                    };
                    segment.split_whitespace().any(is_variable)
                        && source_read_output_budget(
                            &segment
                                .split_whitespace()
                                .map(|word| if is_variable(word) { "operand" } else { word })
                                .collect::<Vec<_>>()
                                .join(" "),
                        )
                        .is_some()
                })
            })
    }) {
        if let Some(command) = options.command_text
            && let Some(summary) = rg_file_summary(output, command, options.applied_token_limit)
        {
            return Some(summary);
        }
        // Preserve the requested source order and the existing truncation/raw
        // artifact recovery path instead of ranking code as diagnostic prose.
        // A later failing command does not make earlier source reads diagnostics.
        // Without per-segment output boundaries, keep the entire mixed stream.
        return None;
    }

    // Replace (never append to) the prose excerpt for recognized compiler JSON.
    // Raw output remains the canonical artifact owned by the caller.
    if let Some(summary) = structured_compiler_summary_with_streams(
        output,
        exit_code,
        timed_out,
        options.applied_token_limit,
        streams,
    ) {
        // Structured compiler summaries carry their own recovery selectors.
        return Some(ShellOutputSummary {
            text: summary,
            first_omitted_line_range: None,
            first_omitted_diagnostic_group: None,
            is_ranked_excerpt: false,
            is_structured: true,
        });
    }

    // A successful command with no diagnostic line has nothing to rank, so the
    // head/warning/tail policy degenerates to positional truncation that drops
    // the middle of a flat list. A summary also reads as complete in a way a
    // truncation notice does not. Leave those to ordinary truncation, which
    // retains the artifact and reports exactly what it withheld. This holds
    // when the output exceeds the caller's token budget as well: the budget is
    // still enforced by that truncation, and a ranked excerpt of source or
    // listing text only sends the model back to re-read what it withheld.
    if !failed
        && !validation
        && !output.lines().any(|line| {
            // Unknown successful scripts often print source signatures or
            // inventory fields containing these words. Require a diagnostic
            // label, not an incidental occurrence inside source evidence.
            let visible = diagnostic_text(line);
            let line = visible.trim_start();
            [
                "error:", "error[", "warning:", "warning[", "fatal:", "npm err!",
            ]
            .iter()
            .any(|prefix| starts_with_ascii_case(line, prefix))
        })
    {
        return None;
    }

    let line_count = output.lines().count();
    let selection = select_lines(output, line_count, failed, validation);
    let selection_policy = if validation {
        "source-ordered failure-focused lines, final status lines, tail"
    } else if failed {
        "source-ordered failure-focused lines, tail"
    } else {
        "source-ordered head, warning/error lines, tail"
    };

    let mut builder = SummaryBuilder::new();
    builder.push_line(SUMMARY_HEADING);
    builder.push_line(format!("- original_lines: {line_count}"));
    builder.push_line(format!("- original_bytes: {}", output.len()));
    builder.push_line(format!("- exit_code: {exit_code}"));
    if timed_out {
        builder.push_line("- timed_out: true");
    }
    builder.push_line(format!("- selection_policy: {selection_policy}"));
    if selection.collapsed_progress_lines > 0 {
        builder.push_line(format!(
            "- collapsed_progress_lines: {} (latest sample retained; raw output unchanged)",
            selection.collapsed_progress_lines
        ));
    }
    let first_omitted_diagnostic_group = selection.first_omitted_group.map(|index| {
        (
            index.saturating_sub(FOCUS_CONTEXT_LINES) + 1,
            (index + FOCUS_CONTEXT_LINES + 1).min(line_count),
        )
    });
    if selection.omitted_groups > 0 {
        let qualifier = if selection.groups_overflowed {
            " (group inventory also capped)"
        } else {
            ""
        };
        // Name the first omitted group so recovery can start at a diagnostic
        // instead of at whatever line the summary happens to skip first.
        let first = first_omitted_diagnostic_group
            .map(|(start, end)| format!("; {FIRST_OMITTED_GROUP_LABEL} {start}-{end}"))
            .unwrap_or_default();
        builder.push_line(format!("- omitted_diagnostic_groups: at least {} (selection-stage lower bound{qualifier}){first}; final fitting may omit additional diagnostics. To read an omitted group, select its line range (numbers at left) or search the retained artifact with read_tool_output instead of reading it whole", selection.omitted_groups));
    }
    builder.push_line("");
    builder.push_line(SELECTED_LINES_HEADING);

    // Candidate quotas reserve space for actionable and final regions before
    // rendering. Emit the selected lines in source order so a diagnostic stays
    // attached to the context that explains it.
    // Borrow only the bounded selection; never copy oversized source lines.
    let mut lines = output.lines();
    let mut next_index = 0;
    let mut selected = selection
        .indexes
        .iter()
        .filter_map(|&index| {
            let line = lines.nth(index - next_index)?;
            next_index = index + 1;
            Some((index, line))
        })
        .collect::<Vec<_>>();
    // Fit source lines AND their gap markers before source-order rendering.
    // Otherwise early progress samples can exhaust the line ceiling and hide
    // the final status even though selection explicitly retained it.
    let available_lines =
        (SUMMARY_MAX_LINES - SUMMARY_FOOTER_LINES).saturating_sub(builder.lines);
    let diagnostic_indexes = selected
        .iter()
        .filter_map(|(index, line)| {
            let kind = classify_line(line);
            (kind.critical || kind.advisory || kind.status).then_some(*index)
        })
        .collect::<Vec<_>>();
    let mut removal_order = selected
        .iter()
        .map(|(index, line)| {
            let kind = classify_line(line);
            let priority = if kind.status {
                4
            } else if kind.critical || kind.advisory {
                3
            } else if progress_line_key(line).is_some() {
                0
            } else if diagnostic_indexes
                .iter()
                .any(|diagnostic| index.abs_diff(*diagnostic) <= FOCUS_CONTEXT_LINES)
            {
                2
            } else {
                1
            };
            (priority, *index)
        })
        .collect::<Vec<_>>();
    removal_order.sort_unstable();
    for (_, remove) in removal_order {
        let gap_lines = selected
            .windows(2)
            .filter(|pair| pair[1].0 != pair[0].0 + 1)
            .count();
        if selected.len() + gap_lines <= available_lines {
            break;
        }
        selected.retain(|(index, _)| *index != remove);
        builder.capped = true;
    }
    if selected.is_empty() {
        return None;
    }
    let gap_bytes: usize = selected
        .windows(2)
        .filter(|pair| pair[1].0 != pair[0].0 + 1)
        .map(|pair| format!("\n... [{} lines omitted]", pair[1].0 - pair[0].0 - 1).len())
        .sum();
    let prefixes: usize = selected
        .iter()
        .map(|(index, _)| format!("{:>5}: ", index + 1).len())
        .sum();
    let available = SUMMARY_MAX_BYTES.saturating_sub(
        SUMMARY_FOOTER_BYTES + builder.text.len() + gap_bytes + prefixes + selected.len(),
    );
    let mut low = 0;
    let mut high = available;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if selected
            .iter()
            .map(|(_, line)| line.len().min(mid))
            .sum::<usize>()
            <= available
        {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let render = |selected: &[(usize, &str)], budget| {
        render_selected_lines(
            builder.clone(),
            selected,
            budget,
            line_count,
            false,
            first_omitted_diagnostic_group,
        )
    };
    let mut line_budget = low;
    let mut summary = render(&selected, line_budget)?;
    if let Some(limit) = options.applied_token_limit
        && codex_utils_string::approx_token_count_exceeds(&summary.text, limit)
    {
        if !(failed || validation) && line_count <= COMPLETE_SUCCESS_MAX_LINES {
            // Every line is selected; abbreviate the long ones further before
            // omitting any whole line.
            let fits = |budget| {
                render(&selected, budget).filter(
                    |rendered| !codex_utils_string::approx_token_count_exceeds(&rendered.text, limit),
                )
            };
            if let Some(minimum) = fits(MIN_COMPLETE_LINE_BYTES.min(line_budget)) {
                let mut low = MIN_COMPLETE_LINE_BYTES.min(line_budget);
                let mut high = line_budget;
                summary = minimum;
                while low < high {
                    let mid = low + (high - low).div_ceil(2);
                    match fits(mid) {
                        Some(rendered) => {
                            low = mid;
                            summary = rendered;
                        }
                        None => high = mid - 1,
                    }
                }
                return (summary.text.len() < output.len()).then_some(summary);
            }
        }
        // The byte ceiling does not honor a caller's smaller token budget (or
        // punctuation-dense diagnostics). Fit the entire selected summary so
        // downstream truncation cannot discard a middle diagnostic region.
        // Give diagnostic context priority over extra head/tail lines before
        // shortening diagnostics themselves. Every omission remains explicit.
        let diagnostic_indexes = selected
            .iter()
            .filter_map(|(index, line)| {
                let kind = classify_line(line);
                (kind.critical || kind.advisory || kind.status).then_some(*index)
            })
            .collect::<Vec<_>>();
        let (kept, mut pruned): (Vec<_>, Vec<_>) = std::mem::take(&mut selected)
            .into_iter()
            .partition(|(index, _)| {
                *index < FOCUS_CONTEXT_LINES
                    || *index >= line_count.saturating_sub(FOCUS_CONTEXT_LINES)
                    || diagnostic_indexes
                        .iter()
                        .any(|diagnostic| index.abs_diff(*diagnostic) <= FOCUS_CONTEXT_LINES)
            });
        selected = kept;
        summary = render(&selected, line_budget)?;
        if !codex_utils_string::approx_token_count_exceeds(&summary.text, limit) {
            // Pruning is coarse. Return the remaining budget to the pruned
            // lines, nearest the tail first, so an output slightly over the
            // budget does not collapse to its diagnostics alone.
            pruned.reverse();
            let mut low = 0;
            let mut high = pruned.len();
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                let mut candidate = selected.clone();
                candidate.extend_from_slice(&pruned[..mid]);
                candidate.sort_unstable_by_key(|(index, _)| *index);
                let rendered = render(&candidate, line_budget)?;
                if codex_utils_string::approx_token_count_exceeds(&rendered.text, limit) {
                    high = mid - 1;
                } else {
                    low = mid;
                    summary = rendered;
                }
            }
            return (summary.text.len() < output.len()).then_some(summary);
        }
        let minimum = render(&selected, 0)?;
        if codex_utils_string::approx_token_count_exceeds(&minimum.text, limit) {
            // Even metadata does not fit. Use ordinary truncation/recovery.
            return None;
        }
        let mut low = 0;
        let mut high = line_budget;
        summary = minimum;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            let candidate = render(&selected, mid)?;
            if codex_utils_string::approx_token_count_exceeds(&candidate.text, limit) {
                high = mid - 1;
            } else {
                low = mid;
                summary = candidate;
            }
        }
        line_budget = low;
        // An empty line selection is less useful than ordinary truncation.
        if line_budget == 0 {
            return None;
        }
    } else if validation
        && line_budget >= 24
        && selected.windows(3).any(|run| {
            let (index, line) = run[0];
            line.len() >= 24 && run[1] == (index + 1, line) && run[2] == (index + 2, line)
        })
        && let Some(folded) = render_selected_lines(
            builder,
            &selected,
            line_budget,
            line_count,
            true,
            first_omitted_diagnostic_group,
        )
        && folded.text.len() < summary.text.len()
        && options.applied_token_limit.is_none_or(|limit| {
            !codex_utils_string::approx_token_count_exceeds(&folded.text, limit)
        })
    {
        // Fold after ordinary selection and budget fitting, never inside the
        // search that adds or removes selected diagnostic context.
        summary = folded;
    }
    (summary.text.len() < output.len()).then_some(summary)
}

struct CompilerSourceLine<'a> {
    text: &'a str,
    recovery_range: Option<(usize, usize)>,
    compacted_fingerprint: Option<u64>,
}

fn structured_compiler_summary_with_streams(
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
                    .is_some_and(|message| message.starts_with("aborting due to "));
                let priority = match diagnostic["level"].as_str() {
                    Some("error" | "fatal") if !summary => 0,
                    Some("warning") => 1,
                    _ => 2,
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
        let level = diagnostic["level"].as_str()?;
        let message = diagnostic["message"].as_str()?;
        let is_abort_summary = message.starts_with("aborting due to ")
            && (message.contains(" previous error") || message.contains(" previous warning"))
            && diagnostic["spans"].as_array().is_some_and(Vec::is_empty);
        errors += usize::from(matches!(level, "error" | "fatal") && !is_abort_summary);
        warnings += usize::from(level == "warning");
        diagnostic["message"].as_str()?;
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
            record_omission(&mut omitted_groups, &removed);
            forget_source(&removed);
            omitted += removed["occurrence_count"].as_u64().unwrap_or(1) as usize;
            omitted_group_count += 1;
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
            "projection": "Recognized clean Cargo build records only; not evidence that tests ran. Recover exact records from the retained output.",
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
            "projection": "Redundant rendered text, code explanations and build artifacts omitted. Identical bodies share bounded occurrences; occurrence_count includes unlisted_occurrences, recoverable through occurrence_recovery_selector. details_omitted marks abbreviated prose/excerpts or omitted children without locations or fixes. Omitted whole diagnostics may include locations and fixes; recover them with recovery_selector against the retained aggregate bytes.",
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
        if matches!(
            item["diagnostic"]["level"].as_str(),
            Some("error" | "fatal")
        ) && compact_compiler_diagnostic(&mut item["diagnostic"])
        {
            item["details_omitted"] = true.into();
            item["recovery_selector"] = recovery_selector(item["source_line"].as_u64()? as usize);
            continue;
        }
        let removed = diagnostics.remove(index);
        record_omission(&mut omitted_groups, &removed);
        forget_source(&removed);
        omitted += removed["occurrence_count"].as_u64().unwrap_or(1) as usize;
        omitted_group_count += 1;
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

const SUMMARY_HEADING: &str = "Shell output summary:";
const FIRST_OMITTED_GROUP_LABEL: &str = "first omitted group at lines";
const SELECTED_LINES_HEADING: &str = "Selected output lines:";

fn render_selected_lines(
    mut builder: SummaryBuilder,
    selected: &[(usize, &str)],
    line_budget: usize,
    line_count: usize,
    collapse_adjacent: bool,
    first_omitted_diagnostic_group: Option<(usize, usize)>,
) -> Option<ShellOutputSummary> {
    let mut previous = None;
    let mut emitted_source_lines = 0;
    // A folded run of identical full lines represents every occurrence; an
    // abbreviated row leaves each covered source line eligible for recovery.
    let mut fully_displayed_lines = Vec::with_capacity(selected.len());
    let mut remaining = selected;
    while let Some((&(index, line), rest)) = remaining.split_first() {
        // Only collapse a consecutive run actually selected for display.
        // Never make separated occurrences or distinct diagnostic lines equal.
        let count = if collapse_adjacent && line.len() >= 24 {
            let kind = classify_line(line);
            if kind.critical || kind.advisory || kind.status {
                1
            } else {
                let mut next = index + 1;
                let count = rest
                    .iter()
                    .take_while(|&&(candidate, value)| {
                        let same = candidate == next && value == line;
                        next += 1;
                        same
                    })
                    .count()
                    + 1;
                if count >= 3 { count } else { 1 }
            }
        } else {
            1
        };
        let before_gap = (builder.text.len(), builder.lines);
        if let Some(previous_index) = previous
            && index != previous_index + 1
            && !builder.push_line(format!(
                "... [{} lines omitted]",
                index - previous_index - 1
            ))
        {
            builder.text.truncate(before_gap.0);
            builder.lines = before_gap.1;
            break;
        }
        {
            let source_line = line;
            builder.capped |= source_line.len() > line_budget;
            let line = summarize_oversized_line(source_line, line_budget);
            let rendered = if count > 1 {
                format!("{:>5}: [×{count}, through line {}] {line}", index + 1, index + count)
            } else {
                format!("{:>5}: {line}", index + 1)
            };
            let before_row = builder.text.len() + usize::from(!builder.text.is_empty());
            if !builder.push_line(&rendered) {
                // A gap describes the next retained line. Keep the pair atomic
                // when the gap uses the last available byte or line slot.
                builder.text.truncate(before_gap.0);
                builder.lines = before_gap.1;
                break;
            }
            emitted_source_lines += count;
            if line.len() == source_line.len()
                && builder.text.len() == before_row + rendered.len()
            {
                fully_displayed_lines.extend(index + 1..=index + count);
            }
        }
        previous = Some(index + count - 1);
        remaining = &remaining[count..];
    }
    let text = builder.finish(emitted_source_lines, line_count)?;
    Some(ShellOutputSummary {
        text,
        first_omitted_line_range: codex_utils_output_truncation::first_omitted_line_range(
            line_count,
            fully_displayed_lines,
        ),
        first_omitted_diagnostic_group,
        is_ranked_excerpt: true,
        is_structured: false,
    })
}

// Bound the borrowed path inventory and the work of ranking it, independently
// of how many records fit in the displayed directory.
const MAX_RG_SUMMARY_PATHS: usize = 4_096;

/// Count path-prefixed rg records before selecting a source-ordered excerpt.
fn rg_file_summary(
    output: &str,
    command: &str,
    token_limit: Option<usize>,
) -> Option<ShellOutputSummary> {
    // Arguments, quoted examples and comments are not executable identity.
    // Mixed readers have no per-command output boundaries, so retain their
    // source-order truncation path rather than labeling source as search hits.
    let commands =
        codex_shell_command::bash::parse_shell_script_into_commands(command).or_else(|| {
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(&[
                "pwsh".into(),
                "-Command".into(),
                command.into(),
            ])
        })?;
    if commands.is_empty()
        || !commands.iter().all(|argv| {
            argv.first().is_some_and(|program| {
                matches!(program.rsplit(['/', '\\']).next(), Some("rg" | "rg.exe"))
            }) && rg_has_path_line_output(argv)
        })
    {
        return None;
    }
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static HIT_DELIMITER: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r":[0-9]+:").expect("rg path and line delimiter")
    });
    let mut files = std::collections::BTreeMap::<&str, usize>::new();
    let mut hits = 0usize;
    let mut other_lines = 0usize;
    // Count every visible hit, never just the excerpt selected below.
    for line in output.lines() {
        let path_start = line.chars().next().map_or(0, char::len_utf8);
        if let Some(delimiter) = HIT_DELIMITER.find(&line[path_start..]) {
            let end = path_start + delimiter.end();
            // Either candidate can be the real boundary: both filenames and
            // matched content can contain this delimiter. The final colon can
            // also start an overlapping second candidate, as in `:12:3:`.
            if HIT_DELIMITER.is_match(&line[end - 1..]) {
                return None;
            }
            let path = &line[..path_start + delimiter.start()];
            if let Some(count) = files.get_mut(path) {
                *count += 1;
            } else {
                if files.len() >= MAX_RG_SUMMARY_PATHS {
                    // Let the caller truncate the original output rather than
                    // rank an incomplete inventory or publish partial totals.
                    return None;
                }
                files.insert(path, 1);
            }
            hits += 1;
        } else {
            other_lines += 1;
        }
    }
    if files.is_empty() {
        return None;
    }
    let limit = token_limit.unwrap_or(8_000).min(8_000);
    let mut ranked = files.iter().collect::<Vec<_>>();
    ranked.sort_by(|(left_path, left_count), (right_path, right_count)| {
        right_count
            .cmp(left_count)
            .then_with(|| left_path.cmp(right_path))
    });
    let mut summary = format!(
        "rg output summary (path:line records in this output, not unique matches): {hits} hits across {} files; {other_lines} other lines. Raw output is unchanged and recoverable.\nPer-file hit counts:\n",
        files.len(),
    );
    let mut listed = 0;
    for (path, count) in ranked.into_iter().take(64) {
        let line = format!("- {}: {count}\n", serde_json::to_string(path).ok()?);
        if codex_utils_string::approx_token_count(&summary)
            + codex_utils_string::approx_token_count(&line)
            > limit / 2
        {
            break;
        }
        summary.push_str(&line);
        listed += 1;
    }
    if listed < files.len() {
        let _ = writeln!(
            summary,
            "- {} additional files omitted from this directory",
            files.len() - listed
        );
    }
    summary.push_str("\nSource-ordered excerpt (not complete):\n");
    let remaining = limit.saturating_sub(codex_utils_string::approx_token_count(&summary) + 64);
    if listed == 0 || remaining == 0 {
        return None;
    }
    let limits = codex_utils_output_truncation::OutputLimitResolution {
        requested_limit: Some(remaining),
        default_limit: limit,
        hard_limit: limit,
        applied_limit: remaining,
    };
    let (excerpt, omitted_lines) =
        codex_utils_output_truncation::formatted_truncate_text_with_recovery(output, limits);
    summary.push_str(&excerpt.text);
    (summary.len() < output.len()).then_some(ShellOutputSummary {
        text: summary,
        first_omitted_line_range: omitted_lines.first().copied(),
        first_omitted_diagnostic_group: None,
        is_ranked_excerpt: false,
        is_structured: false,
    })
}

/// Text records are not self-describing: `1:worker:123:...` may be content
/// from --no-filename, not a path. Admit only an explicit untransformed format;
/// ambiguous/default/configured modes retain ordinary truncation instead.
fn rg_has_path_line_output(argv: &[String]) -> bool {
    let mut filename = false;
    let mut line_number = false;
    let mut no_heading = false;
    let mut no_config = false;
    let mut no_color = false;
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "--with-filename" | "-H" => filename = true,
            "--line-number" | "-n" => line_number = true,
            "--no-heading" => no_heading = true,
            "--no-config" => no_config = true,
            "--color=never" => no_color = true,
            "--color" => {
                no_color = args.next().is_some_and(|value| value == "never");
            }
            "-e" | "--regexp" | "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-T"
            | "--type-not" => {
                if args.next().is_none() {
                    return false;
                }
            }
            "--hidden" | "--no-hidden" | "--no-ignore" | "--no-ignore-parent"
            | "--no-ignore-global" | "--fixed-strings" | "-F" | "--ignore-case" | "-i"
            | "--smart-case" | "-S" | "--case-sensitive" | "-s" | "--word-regexp" | "-w"
            | "--line-regexp" | "-x" => {}
            option if option.starts_with('-') => return false,
            _ => {}
        }
    }
    filename && line_number && no_heading && no_config && no_color
}

/// Reads, searches, and listings are source material, not diagnostics: ranking
/// their lines hoists incidental "error" text above the code around it, and
/// the model then re-reads the file to recover the order. Bash scripts are
/// classified by the shared parser; PowerShell scripts, which that parser does
/// not understand, are accepted only when every command position is a known
/// read-only cmdlet, alias, or control-flow keyword.
pub fn source_read_output_budget(command: &str) -> Option<usize> {
    let has_source_reader = command
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .any(|word| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "rg" | "grep"
                    | "cat"
                    | "head"
                    | "tail"
                    | "sed"
                    | "ls"
                    | "find"
                    | "get-content"
                    | "gc"
                    | "select-string"
                    | "sls"
                    | "get-childitem"
                    | "gci"
                    | "dir"
            )
        });
    (has_source_reader && is_read_only_command(command)).then_some(10_000)
}

pub fn is_read_only_command(command: &str) -> bool {
    crate::command_mutation::script_is_read_only(command)
}

/// Splits a PowerShell script at every position that can start a command:
/// statement separators, pipes, conditional chains, script blocks, and
/// sub-expressions. Quoted text and comments are data, so the `|` in
/// `rg -n 'fn |impl '` does not start a command. Returns `None` for syntax this
/// scanner does not model: here-strings, block comments, typographic quotes,
/// and `$(...)` inside double quotes, which runs a command.
fn powershell_command_segments(script: &str) -> Option<Vec<&str>> {
    if script.contains("@'")
        || script.contains("@\"")
        || script.contains("<#")
        || script.contains(['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'])
        || script.contains(['\u{201C}', '\u{201D}', '\u{201E}'])
    {
        return None;
    }
    let mut segments = Vec::new();
    let mut start = 0;
    let mut token_start = true;
    let mut characters = script.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        let at_token_start = token_start;
        token_start = character.is_whitespace();
        match character {
            '\'' => {
                // A doubled quote is a literal quote inside a verbatim string.
                while let Some((_, next)) = characters.next() {
                    if next == '\'' && characters.next_if(|&(_, c)| c == '\'').is_none() {
                        break;
                    }
                }
            }
            '"' => {
                while let Some((_, next)) = characters.next() {
                    match next {
                        '`' => {
                            characters.next();
                        }
                        '$' if characters.peek().is_some_and(|&(_, c)| c == '(') => return None,
                        '"' if characters.next_if(|&(_, c)| c == '"').is_none() => break,
                        _ => {}
                    }
                }
            }
            '`' => {
                characters.next();
            }
            '#' if at_token_start => {
                segments.push(&script[start..index]);
                while characters
                    .next_if(|&(_, c)| c != '\n' && c != '\r')
                    .is_some()
                {}
                start = characters.peek().map_or(script.len(), |&(next, _)| next);
            }
            ';' | '|' | '\n' | '\r' | '{' | '(' => {
                segments.push(&script[start..index]);
                start = index + character.len_utf8();
                token_start = true;
            }
            '&' if characters.next_if(|&(_, c)| c == '&').is_some() => {
                segments.push(&script[start..index]);
                start = index + 2;
                token_start = true;
            }
            _ => {}
        }
    }
    segments.push(&script[start..]);
    Some(segments)
}

/// Only a proved standalone search owns the whole process status.
/// A trailing search may never execute (exit, exec, throw, cancellation, etc.).
pub fn ends_with_native_search(command: &str) -> bool {
    let Some(argv) = codex_shell_command::validation::standalone_argv(command) else {
        return false;
    };
    let Some(program) = argv.first() else {
        return false;
    };
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    matches!(
        program.strip_suffix(".exe").unwrap_or(&program),
        "rg" | "grep" | "findstr"
    )
}

#[derive(Clone, Copy, Default)]
struct LineClassification {
    critical: bool,
    advisory: bool,
    status: bool,
}

pub fn is_critical_output_line(line: &str) -> bool {
    let visible = diagnostic_text(line);
    critical_line(&visible, visible.trim_start())
}

fn critical_line(line: &str, trimmed: &str) -> bool {
    starts_with_ascii_case(trimmed, "Traceback (most recent call last):")
            || is_python_exception_line(trimmed)
            || starts_with_diagnostic_label_ascii_case(trimmed, "error")
            || starts_with_diagnostic_label_ascii_case(trimmed, "failed")
            || starts_with_diagnostic_label_ascii_case(trimmed, "failure")
            || starts_with_diagnostic_label_ascii_case(trimmed, "panic")
            || starts_with_diagnostic_label_ascii_case(trimmed, "fatal")
            || compiler_location_error(trimmed)
            || starts_with_ascii_case(trimmed, "fail [")
            || starts_with_ascii_case(trimmed, "--- fail:")
            || strip_prefix_ascii_case(trimmed, "try ").is_some_and(|retry| {
                find_ascii_case(retry, " fail [").is_some_and(|separator| {
                    let attempt = &retry[..separator];
                    !attempt.is_empty() && attempt.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            || starts_with_ascii_case(trimmed, "failures:")
            // Failed suites must survive later passing status lines in a
            // multi-package run, even when their detailed errors were omitted.
            || contains_ascii_case(line, "test result: failed")
            || starts_with_ascii_case(trimmed, "panicked at ")
            || contains_ascii_case(line, " panicked at ")
            || find_ascii_case(line, " error:").is_some_and(|start| {
                let prefix = line[..start].trim();
                prefix.ends_with(':') || prefix.eq_ignore_ascii_case("compiler")
            })
            // TypeScript diagnostics use "error TS<digits>:" after a location.
            || find_ascii_case(line, "error ts").is_some_and(|start| {
                line[start + "error ts".len()..].split_once(':').is_some_and(|(number, _)| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            || contains_ascii_case(line, "npm err!")
}

fn classify_line(line: &str) -> LineClassification {
    let visible = diagnostic_text(line);
    let line = visible.as_ref();
    let trimmed = line.trim_start();
    LineClassification {
        critical: critical_line(line, trimmed),
        advisory: contains_word_ascii_case(line, "warning")
            || trimmed.starts_with("-->")
            || starts_with_ascii_case(trimmed, "note:")
            || starts_with_ascii_case(trimmed, "help:"),
        status: contains_ascii_case(line, "test result:")
            || contains_ascii_case(line, "failures:")
            || contains_ascii_case(line, "failed.")
            || (contains_word_ascii_case(line, "passed")
                && (starts_with_ascii_case(trimmed, "test ")
                    || starts_with_ascii_case(trimmed, "tests ")
                    || starts_with_ascii_case(trimmed, "suite ")
                    || find_ascii_case(trimmed, " passed").is_some_and(|separator| {
                        let count = &trimmed[..separator];
                        !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
                    })))
            || contains_ascii_case(line, "finished ")
            || starts_with_diagnostic_label_ascii_case(trimmed, "error")
            || starts_with_ascii_case(trimmed, "summary:")
            || starts_with_ascii_case(trimmed, "summary ["),
    }
}

fn compiler_location_error(line: &str) -> bool {
    // Do not classify quoted source/prose merely because it contains an error
    // spelling. Require a compiler-style location before the diagnostic label.
    let first_quote = line.find(['"', '\'']);
    line.match_indices(": ").any(|(separator, _)| {
        let diagnostic = &line[separator + 2..];
        let diagnostic_error = starts_with_ascii_case(diagnostic, "fatal error:")
            || strip_prefix_ascii_case(diagnostic, "fatal error ")
                .or_else(|| strip_prefix_ascii_case(diagnostic, "error "))
                .and_then(|coded| coded.split_once(':'))
                .is_some_and(|(code, _)| {
                    code.strip_prefix('C').is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                    })
                });
        if !diagnostic_error || first_quote.is_some_and(|quote| quote < separator) {
            return false;
        }
        let location = line[..separator].trim();
        if let Some(location) = location.strip_suffix(')') {
            location
                .rsplit_once('(')
                .is_some_and(|(path, coordinates)| {
                    !path.is_empty()
                        && !coordinates.is_empty()
                        && coordinates.split(',').all(|part| {
                            !part.trim().is_empty()
                                && part.trim().bytes().all(|byte| byte.is_ascii_digit())
                        })
                })
        } else {
            location.rsplit_once(':').is_some_and(|(path, number)| {
                !path.is_empty()
                    && !number.is_empty()
                    && number.bytes().all(|byte| byte.is_ascii_digit())
            })
        }
    })
}

/// Strip SGR styling, not source text or other terminal controls. Classification
/// and block identity use this view; display/recovery still use the original.
fn diagnostic_text(line: &str) -> std::borrow::Cow<'_, str> {
    let mut remaining = line;
    let mut pending = line;
    let mut visible = None::<String>;
    while let Some((_, parameters)) = remaining.split_once("\x1b[") {
        if let Some(end) = parameters
            .bytes()
            .position(|byte| !(byte.is_ascii_digit() || matches!(byte, b';' | b':')))
            .filter(|&end| parameters.as_bytes()[end] == b'm')
        {
            let prefix_len = pending.len() - parameters.len() - 2;
            visible
                .get_or_insert_with(String::new)
                .push_str(&pending[..prefix_len]);
            pending = &parameters[end + 1..];
            remaining = pending;
        } else {
            remaining = parameters;
        }
    }
    if let Some(mut visible) = visible {
        visible.push_str(pending);
        std::borrow::Cow::Owned(visible)
    } else {
        std::borrow::Cow::Borrowed(line)
    }
}

fn is_python_exception_line(line: &str) -> bool {
    let Some((name, _)) = line.split_once(':') else {
        return false;
    };
    (name.ends_with("Error")
        || name.ends_with("Exception")
        || matches!(name, "KeyboardInterrupt" | "SystemExit"))
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
}

fn contains_word_ascii_case(line: &str, word: &str) -> bool {
    line.split(|character: char| {
        !character.is_alphanumeric() && character != '_' && character != '-'
    })
    .any(|candidate| candidate.eq_ignore_ascii_case(word))
}

fn starts_with_diagnostic_label_ascii_case(line: &str, label: &str) -> bool {
    strip_prefix_ascii_case(line, label).is_some_and(|remainder| {
        matches!(
            remainder.as_bytes().first(),
            None | Some(b':') | Some(b'[') | Some(b'.') | Some(b' ')
        )
    })
}

fn starts_with_ascii_case(line: &str, prefix: &str) -> bool {
    strip_prefix_ascii_case(line, prefix).is_some()
}

fn strip_prefix_ascii_case<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.as_bytes()
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix.as_bytes()))
        .then(|| &line[prefix.len()..])
}

fn contains_ascii_case(line: &str, needle: &str) -> bool {
    find_ascii_case(line, needle).is_some()
}

fn find_ascii_case(line: &str, needle: &str) -> Option<usize> {
    find_ascii_case_bytes(line.as_bytes(), needle.as_bytes())
}

pub fn find_ascii_case_bytes(line: &[u8], needle: &[u8]) -> Option<usize> {
    let (&first, _) = needle.split_first()?;
    if needle.len() > line.len() {
        return None;
    }
    // Keep short keyword probes allocation-free; KMP bounds long near-matches
    // without folding or copying the (potentially multi-MiB) source buffer.
    if needle.len() >= 32 {
        let needle: Vec<_> = needle.iter().map(u8::to_ascii_lowercase).collect();
        let mut prefix = vec![0; needle.len()];
        let mut matched = 0;
        for index in 1..needle.len() {
            while matched > 0 && needle[index] != needle[matched] {
                matched = prefix[matched - 1];
            }
            if needle[index] == needle[matched] {
                matched += 1;
            }
            prefix[index] = matched;
        }
        matched = 0;
        for (index, byte) in line.iter().enumerate() {
            let byte = byte.to_ascii_lowercase();
            while matched > 0 && byte != needle[matched] {
                matched = prefix[matched - 1];
            }
            if byte == needle[matched] {
                matched += 1;
                if matched == needle.len() {
                    return Some(index + 1 - matched);
                }
            }
        }
        return None;
    }
    memchr::memchr2_iter(first.to_ascii_lowercase(), first.to_ascii_uppercase(), line).find(
        |&index| {
            line.get(index..index + needle.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(needle))
        },
    )
}

// The selector retains at most 64 diagnostic groups and a fixed number of
// indexes, regardless of log length. Text is borrowed from the captured output.
const MAX_DIAGNOSTIC_GROUPS: usize = 64;

struct LineSelection {
    indexes: BTreeSet<usize>,
    omitted_groups: usize,
    /// Zero-based headline of the first diagnostic group left out of `indexes`.
    first_omitted_group: Option<usize>,
    groups_overflowed: bool,
    collapsed_progress_lines: usize,
}

const MAX_PROGRESS_KEY_BYTES: usize = 4 * 1024;

fn progress_line_key(line: &str) -> Option<String> {
    // Long lines still take ordinary summary/recovery paths; never scan or
    // allocate them again just to construct an optional progress identity.
    if line.len() > MAX_PROGRESS_KEY_BYTES
        || !(contains_word_ascii_case(line, "elapsed") || contains_word_ascii_case(line, "progress"))
        || !line.bytes().any(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let kind = classify_line(line);
    // Never normalize diagnostic identities, file inventories, or JSON records.
    if kind.critical
        || kind.advisory
        || kind.status
        || (line.trim_start().starts_with(['{', '['])
            && serde_json::from_str::<serde_json::Value>(line).is_ok())
    {
        return None;
    }
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static COUNTERS: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"(?i)\b(?P<elapsed>elapsed\s+)\d+(?:\.\d+)?(?P<unit>ms|s)\b",
            r"|\b(?P<progress>progress\s+)\d+(?P<total>/\d+|%)"
        ))
        .expect("valid progress counters")
    });
    if !COUNTERS.is_match(line) {
        return None;
    }
    // Elapsed-only records may be independent measurements. Keep distinct
    // values in the existing bounded directory; only explicit progress
    // counters authorize replacing previous numeric samples with the latest.
    if !contains_word_ascii_case(line, "progress") {
        return Some(line.to_string());
    }
    let key = COUNTERS.replace_all(line, "${elapsed}${progress}<counter>${unit}${total}");
    (key.len() <= MAX_PROGRESS_KEY_BYTES).then(|| key.into_owned())
}

fn select_lines(output: &str, line_count: usize, failed: bool, validation: bool) -> LineSelection {
    let mut progress = std::collections::BTreeMap::new();
    let mut collapsed_progress_lines = 0;
    for (index, line) in output.lines().enumerate() {
        if let Some(key) = progress_line_key(line) {
            // Bound metadata even for a pathological stream of distinct progress.
            if (progress.len() < MAX_DIAGNOSTIC_GROUPS || progress.contains_key(&key))
                && progress.insert(key, index).is_some()
            {
                collapsed_progress_lines += 1;
            }
        }
    }
    let mut groups: Vec<(Option<String>, usize, usize)> = Vec::new();
    let mut groups_overflowed = false;
    let mut lines = output.lines().enumerate().peekable();
    while let Some((index, line)) = lines.next() {
        let visible = diagnostic_text(line);
        let headline = visible.trim_start();
        if !critical_line(&visible, headline) {
            continue;
        }
        // Headlines are not block identities. Keep the complete bounded
        // assertion/owner context; unknown or oversized blocks stay distinct.
        let recognized = [
            "error:",
            "error[",
            "thread '",
            "failed ",
            "--- fail:",
            "traceback (most recent call last):",
        ]
        .into_iter()
        .find(|prefix| starts_with_ascii_case(headline, prefix));
        let mut raw_bytes = line.len();
        let mut bounded = recognized.is_some() && raw_bytes <= 4096;
        let mut block = String::new();
        if let Some(prefix) = recognized.filter(|_| bounded) {
            let offset = visible.len() - headline.len();
            block = visible.into_owned();
            // Only the label is case-normalized; case in assertion bodies,
            // span paths, error codes and messages remains identity-bearing.
            block[offset..offset + prefix.len()].make_ascii_lowercase();
        }
        let mut block_end = index + 1;
        for (offset, (next_index, next)) in lines.clone().enumerate() {
            if !bounded {
                break;
            }
            let visible = diagnostic_text(next);
            if visible.is_empty() || critical_line(&visible, visible.trim_start()) {
                break;
            }
            raw_bytes += next.len() + 1;
            if offset >= 64 || raw_bytes > 4096 {
                bounded = false;
                break;
            }
            block.push('\n');
            block.push_str(&visible);
            block_end = next_index + 1;
        }
        let identity = bounded.then_some(block);
        if identity.is_none() || !groups.iter().any(|(text, _, _)| *text == identity) {
            if groups.len() == MAX_DIAGNOSTIC_GROUPS {
                groups_overflowed = true;
                // Retain the latest distinct group as well as the stable prefix.
                groups.pop();
            }
            groups.push((identity, index, block_end));
        }
    }
    let group_count = groups.len();
    let critical: Vec<usize> = if group_count <= MAX_FOCUS_MATCHES {
        groups.iter().map(|(_, index, _)| *index).collect()
    } else {
        groups[..MAX_FOCUS_MATCHES / 2]
            .iter()
            .chain(groups[group_count - MAX_FOCUS_MATCHES / 2..].iter())
            .map(|(_, index, _)| *index)
            .collect()
    };
    let mut indexes = BTreeSet::new();
    for &index in &critical {
        indexes.extend(
            index.saturating_sub(FOCUS_CONTEXT_LINES)
                ..(index + FOCUS_CONTEXT_LINES + 1).min(line_count),
        );
    }
    // Preserve the first complete actionable block while keeping the overall
    // line/byte ceilings authoritative. Longer blocks remain recoverable via
    // the existing omission ranges rather than growing output without bound.
    if let Some((Some(_), start, end)) = groups.iter()
        .find(|(identity, start, end)| identity.is_some() && end - start <= 40)
    {
        indexes.extend(*start..*end);
    }
    let mut advisory_slots = MAX_FOCUS_MATCHES - critical.len();
    let mut statuses = VecDeque::new();
    for (index, line) in output.lines().enumerate() {
        let classification = classify_line(line);
        if classification.advisory && advisory_slots > 0 && !indexes.contains(&index) {
            indexes.extend(
                index.saturating_sub(FOCUS_CONTEXT_LINES)
                    ..(index + FOCUS_CONTEXT_LINES + 1).min(line_count),
            );
            advisory_slots -= 1;
        }
        if (failed || validation) && classification.status && !indexes.contains(&index) {
            if statuses.len() == MAX_STATUS_MATCHES {
                statuses.pop_front();
            }
            statuses.push_back(index);
        }
    }
    indexes.extend(statuses);
    if !(failed || validation) || indexes.is_empty() {
        indexes.extend(0..SUCCESS_HEAD_LINES.min(line_count));
    }
    let tail = if failed {
        FAILURE_TAIL_LINES
    } else if validation {
        VALIDATION_SUCCESS_TAIL_LINES
    } else {
        SUCCESS_TAIL_LINES
    };
    indexes.extend(line_count.saturating_sub(tail)..line_count);
    if !(failed || validation) && line_count <= COMPLETE_SUCCESS_MAX_LINES {
        indexes.extend(0..line_count);
    }
    indexes.extend(progress.values().copied());
    let mut lines = output.lines();
    let mut next_index = 0;
    indexes.retain(|&index| {
        let Some(line) = lines.nth(index - next_index) else { return false; };
        next_index = index + 1;
        !progress_line_key(line).is_some_and(|key| {
            progress.get(&key).is_some_and(|latest| *latest != index)
        })
    });
    // Count groups whose representative is absent, including context/tail
    // coverage. After overflow this is a lower bound, never a claim of completeness.
    let omitted_groups = groups
        .iter()
        .filter(|(_, index, _)| !indexes.contains(index))
        .count()
        + usize::from(groups_overflowed);
    let first_omitted_group = groups
        .iter()
        .map(|(_, index, _)| *index)
        .filter(|index| !indexes.contains(index))
        .min();
    LineSelection {
        indexes,
        omitted_groups,
        first_omitted_group,
        groups_overflowed,
        collapsed_progress_lines,
    }
}

#[derive(Clone)]
struct SummaryBuilder {
    text: String,
    lines: usize,
    capped: bool,
}

impl SummaryBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            lines: 0,
            capped: false,
        }
    }

    fn push_line(&mut self, line: impl AsRef<str>) -> bool {
        if self.is_full() {
            self.capped = true;
            return false;
        }

        let line = line.as_ref();
        let separator_bytes = usize::from(!self.text.is_empty());
        let remaining = SUMMARY_MAX_BYTES
            .saturating_sub(SUMMARY_FOOTER_BYTES)
            .saturating_sub(self.text.len())
            .saturating_sub(separator_bytes);
        if remaining == 0 {
            self.capped = true;
            return false;
        }
        let rendered = if line.len() > remaining {
            self.capped = true;
            summarize_oversized_line(line, remaining)
        } else {
            std::borrow::Cow::Borrowed(line)
        };

        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(&rendered);
        self.lines += 1;
        true
    }

    fn is_full(&self) -> bool {
        self.lines >= SUMMARY_MAX_LINES - SUMMARY_FOOTER_LINES
            || self.text.len() >= SUMMARY_MAX_BYTES - SUMMARY_FOOTER_BYTES
    }

    fn finish(mut self, emitted_source_lines: usize, original_lines: usize) -> Option<String> {
        if self.text.trim().is_empty() {
            return None;
        }
        let _ = write!(
            self.text,
            "\n- emitted_source_lines: {emitted_source_lines}\n- omitted_source_lines: {}",
            original_lines.saturating_sub(emitted_source_lines),
        );
        if self.capped && !self.text.ends_with("[summary capped]") {
            if !self.text.is_empty() {
                self.text.push('\n');
            }
            self.text.push_str("[summary capped]");
        }
        Some(self.text)
    }
}

fn summarize_oversized_line(line: &str, max_bytes: usize) -> std::borrow::Cow<'_, str> {
    const MARKER: &str = " ... [line truncated] ... ";
    if line.len() <= max_bytes {
        return std::borrow::Cow::Borrowed(line);
    }
    if max_bytes <= MARKER.len() {
        return std::borrow::Cow::Borrowed(&line[..line.floor_char_boundary(max_bytes)]);
    }

    let payload_bytes = max_bytes - MARKER.len();
    let head_bytes = payload_bytes / 2;
    let tail_bytes = payload_bytes - head_bytes;
    let head = &line[..line.floor_char_boundary(head_bytes)];
    let tail_start = line.ceil_char_boundary(line.len().saturating_sub(tail_bytes));
    let tail = &line[tail_start..];
    std::borrow::Cow::Owned(format!("{head}{MARKER}{tail}"))
}




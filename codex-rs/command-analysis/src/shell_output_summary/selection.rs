//! Classify plain-text diagnostics and select a bounded set of source line indexes.

use std::collections::BTreeSet;
use std::collections::VecDeque;

use super::COMPLETE_SUCCESS_MAX_LINES;
use super::FOCUS_CONTEXT_LINES;
use super::MAX_DIAGNOSTIC_GROUPS;

const SUCCESS_HEAD_LINES: usize = 24;
const SUCCESS_TAIL_LINES: usize = 64;
const VALIDATION_SUCCESS_TAIL_LINES: usize = 16;
const FAILURE_TAIL_LINES: usize = 140;
// Keep the selected ranges below the summary line ceiling even when every
// match is disjoint and receives the full context window. This leaves room for
// the failure tail, final statuses, separators, and summary metadata.
const MAX_FOCUS_MATCHES: usize = 8;
const MAX_STATUS_MATCHES: usize = 8;

#[derive(Clone, Copy, Default)]
pub(super) struct LineClassification {
    pub(super) critical: bool,
    pub(super) advisory: bool,
    pub(super) status: bool,
}

impl LineClassification {
    pub(super) fn is_diagnostic(self) -> bool {
        self.critical || self.advisory || self.status
    }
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

pub(super) fn classify_line(line: &str) -> LineClassification {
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
            // rustc --error-format=short (Cargo --message-format=short)
            // prefixes both coded and uncoded errors with file:line:column.
            || starts_with_ascii_case(diagnostic, "error:")
            || strip_prefix_ascii_case(diagnostic, "error[E")
                .and_then(|coded| coded.split_once("]:"))
                .is_some_and(|(digits, _)| digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()))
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
pub(super) fn diagnostic_text(line: &str) -> std::borrow::Cow<'_, str> {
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

pub(super) fn starts_with_ascii_case(line: &str, prefix: &str) -> bool {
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

pub(super) struct LineSelection {
    pub(super) indexes: BTreeSet<usize>,
    pub(super) omitted_groups: usize,
    /// Zero-based headline of the first diagnostic group left out of `indexes`.
    pub(super) first_omitted_group: Option<usize>,
    pub(super) groups_overflowed: bool,
    pub(super) collapsed_progress_lines: usize,
}

const MAX_PROGRESS_KEY_BYTES: usize = 4 * 1024;

pub(super) fn progress_line_key(line: &str) -> Option<String> {
    // Long lines still take ordinary summary/recovery paths; never scan or
    // allocate them again just to construct an optional progress identity.
    if line.len() > MAX_PROGRESS_KEY_BYTES
        || !(contains_word_ascii_case(line, "elapsed") || contains_word_ascii_case(line, "progress"))
        || !line.bytes().any(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    // Never normalize diagnostic identities, file inventories, or JSON records.
    if classify_line(line).is_diagnostic()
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

pub(super) fn select_lines(
    output: &str,
    line_count: usize,
    failed: bool,
    validation: bool,
) -> LineSelection {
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

//! Lossless display layouts for commands with a verified, retained output.

use codex_code_mode_protocol::command_outcome::ExecutionState;
use codex_protocol::git_eol_warning::WARNING_OPENING;
use codex_protocol::git_eol_warning::split_warning;
use serde_json::Value;

// Cells took the rows below for result fields. A pattern without escapes
// survives being copied out of this JSON string.
const STDOUT_SHAPE: &str =
    "script: .stdout is the exact string, .stdout.match(/.+/g) its nonempty lines; the result has no field for the rows below";
const OUTPUT_SHAPE: &str =
    "script: .output is display text; .stdout and .stderr are separate strings";

/// Compact only the whole presentation of an exact retained command result.
pub(super) fn compact_retained_stdout(raw: &Value, printed: &mut serde_json::Map<String, Value>) {
    let (Some(stdout), Some(stderr), Some(display)) =
        (raw["stdout"].as_str(), raw["stderr"].as_str(), raw["output"].as_str())
    else {
        return;
    };
    let bytes = stdout.len().saturating_add(stderr.len());
    if !(512..=128 * 1024).contains(&bytes)
        || raw["exit_code"] != 0
        || raw["execution_state"] != ExecutionState::Exited.as_str()
        || !raw["session_id"].is_null()
        || !raw["error"].is_null()
        || !raw["tool_failure"].is_null()
        || !raw["output_decoding_notice"].is_null()
        || !raw["raw_output_artifact_error"].is_null()
        || !raw["recovery"].is_null()
        || !raw.pointer("/session_capabilities/shutdown").is_none_or(Value::is_null)
        || raw["process_exited"] != true
        || raw["output_drained"] != true
        || raw["output_complete"] != true
        || raw["output_reduced"] != false
        || raw["streams_complete"] != true
        || raw["stream_chunks_complete"] != true
        || raw["retained_artifact_complete"] != true
        || raw["raw_output_artifact_retention_limit_hit"] != false
        || printed.get("output").and_then(Value::as_str) != Some(display)
        || printed.contains_key("display_only")
        || printed.contains_key("stdout_line_runs")
    {
        return;
    }
    // Bind the compact presentation to the producer's exact complete capture.
    let Some(artifact_id) = raw["raw_output_artifact_id"].as_str().filter(|id| !id.is_empty())
    else {
        return;
    };
    let bytes = bytes as u64;
    let reference = &raw["output_reference"];
    if raw["raw_output_artifact_bytes"] != bytes
        || reference["artifact_id"] != artifact_id
        || !codex_code_mode_protocol::available_capture(reference)
        || reference["retained_bytes"] != bytes
        || reference.pointer("/recovery/arguments/artifact_id").and_then(Value::as_str)
            != Some(artifact_id)
    {
        return;
    }
    if !stderr.is_empty() || display != stdout {
        // Exact merged displays and Windows LF views use a separate codec.
        // Never pass normalized bytes to the exact-stdout layouts below.
        let warnings = !stderr.is_empty();
        if display.len() > 128 * 1024 || display.contains(['\0', '\x1b'])
            || printed.contains_key("retained_output")
            || printed.contains_key("raw_output_artifact_id")
            || printed.contains_key("output_in_order_with_git_warnings")
            || printed.contains_key("output_in_order_with_numbered_lines")
            || (warnings && !stderr.contains(WARNING_OPENING))
            || (!warnings && stdout.replace("\r\n", "\n") != display)
        {
            return;
        }
        if let Some(candidate) = compact_display_runs(display, warnings) {
            // This layout factors every repeated label in a run. The surrounding
            // literal spans are not redundant; require the complete replacement
            // (including its artifact route) to shrink as well.
            let plain = serde_json::json!({"output": display}).to_string();
            select_command_layout(
                printed, display, artifact_id, OUTPUT_SHAPE, &plain, plain.len() - 1,
                std::iter::once(candidate),
            );
        }
        return;
    }
    let mut runs: Vec<(usize, &str)> = Vec::new();
    for line in stdout.split_inclusive('\n') {
        if let Some((count, previous)) = runs.last_mut()
            && *previous == line
        {
            *count += 1;
        } else {
            runs.push((1, line));
        }
    }
    let runs = serde_json::json!({"stdout_line_runs": runs});
    // Every layout but line runs starts from the same regular-line split, so
    // it is made once. Layouts are built in the same preference order, each
    // only when its turn comes, so a rejected one is dropped before the next.
    let regular = stdout_regular_lines(stdout);
    let regular = regular.as_ref().map(|(ending, lines)| (*ending, lines.as_slice()));
    let candidates = std::iter::once_with(|| Some(runs))
        .chain(std::iter::once_with(|| {
            regular.and_then(|(ending, lines)| compact_stdout_line_paths(ending, lines))
        }))
        .chain(std::iter::once_with(|| {
            regular.and_then(|(ending, lines)| compact_stdout_search_hits(ending, lines))
        }))
        .chain(
            [GitStdoutLayout::ShortStatus, GitStdoutLayout::NameStatus, GitStdoutLayout::Numstat]
                .into_iter()
                .map(|layout| {
                    regular.and_then(|(ending, lines)| compact_stdout_git_rows(ending, lines, layout))
                }),
        );
    // Exact stdout layouts still require a quarter of the whole encoding saved.
    let plain = serde_json::json!({"output": stdout}).to_string();
    select_command_layout(
        printed, stdout, artifact_id, STDOUT_SHAPE, &plain, plain.len() * 3 / 4,
        candidates.flatten(),
    );
}

// Preserve literal nonmatches and exact separators. These layouts describe the
// displayed text only: line numbers and offsets are not retained-log selectors.
fn compact_display_runs(display: &str, warnings: bool) -> Option<Value> {
    // Key by exact warning direction or by exact path including the separator.
    fn split(line: &str, warnings: bool) -> Option<(&str, &str)> {
        if warnings {
            let (path, _) = split_warning(line.strip_suffix('\n')?)?;
            let suffix = &line[WARNING_OPENING.len() + path.len()..];
            return (!path.contains('\r')).then_some((suffix, path));
        }
        let drive = line.as_bytes().first()?.is_ascii_alphabetic()
            && line.as_bytes().get(1) == Some(&b':');
        let offset = if drive { 2 } else { 0 };
        let separator = offset + line.get(offset..)?.find(':')?;
        let (prefix, body) = line.split_at(separator + 1);
        let (digits, _) = body.split_once(':')?;
        (prefix.contains(['/', '\\']) && !prefix.contains(['\t', '\r', '\n'])
            && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then_some((prefix, body))
    }
    let mut lines = display.split_inclusive('\n').peekable();
    let mut chunks = Vec::new();
    let mut plain = String::new();
    while let Some(first) = lines.next() {
        let Some((key, value)) = split(first, warnings) else {
            plain.push_str(first);
            continue;
        };
        let mut values = vec![value];
        while let Some((next, value)) = lines.peek().and_then(|line| split(line, warnings)) {
            if next != key {
                break;
            }
            values.push(value);
            lines.next();
        }
        if values.len() == 1 {
            plain.push_str(first);
            continue;
        }
        if !plain.is_empty() {
            chunks.push(Value::String(std::mem::take(&mut plain)));
        }
        chunks.push(if warnings {
            serde_json::json!({"before_path": WARNING_OPENING, "paths": values, "after_each_path": key})
        } else {
            serde_json::json!({"prefix_each_line": key, "numbered_lines": values})
        });
    }
    if chunks.is_empty() {
        return None;
    }
    if !plain.is_empty() {
        chunks.push(Value::String(plain));
    }
    Some(if warnings {
        serde_json::json!({"output_in_order_with_git_warnings": chunks})
    } else {
        serde_json::json!({"output_in_order_with_numbered_lines": chunks})
    })
}

fn select_command_layout(
    printed: &mut serde_json::Map<String, Value>,
    display: &str,
    artifact_id: &str,
    shape: &str,
    plain: &str,
    max_encoded_bytes: usize,
    candidates: impl Iterator<Item = Value>,
) {
    let mut plain_tokens = None;
    let mut best = None;
    for mut candidate in candidates {
        // Label the layout before its rows and charge the label to both savings thresholds.
        let Some(layout) = candidate.as_object_mut() else { continue; };
        layout.shift_insert(0, "display_only".into(), Value::from(shape));
        layout.insert("raw_output_artifact_id".into(), Value::from(artifact_id));
        let serialized = candidate.to_string();
        let bytes = serialized.len();
        if bytes > max_encoded_bytes {
            continue;
        }
        use codex_utils_output_truncation::model_token_count;
        let tokens = model_token_count(&serialized);
        let plain_tokens = *plain_tokens.get_or_insert_with(|| model_token_count(plain));
        if tokens.saturating_add(8) <= plain_tokens
            && best.as_ref().is_none_or(|(previous, _)| (tokens, bytes) < *previous)
        {
            best = Some(((tokens, bytes), candidate));
        }
    }
    if let Some((_, Value::Object(replacement))) = best {
        printed.shift_remove("output");
        if printed.get("retained_output").and_then(Value::as_str) == Some(display) {
            printed.shift_remove("retained_output");
        }
        printed.extend(replacement);
    }
}

fn stdout_regular_lines(stdout: &str) -> Option<(&'static str, Vec<&str>)> {
    let ending = if stdout.contains("\r\n") { "\r\n" } else { "\n" };
    let body = stdout.strip_suffix(ending)?;
    let lines: Vec<_> = body.split(ending).take(2049).collect();
    if !(8..=2048).contains(&lines.len()) || lines.iter().any(|line| {
        line.is_empty() || line.contains(['\r', '\n', '\u{0}', '\u{1b}'])
    }) {
        return None;
    }
    Some((ending, lines))
}

// The string is kept verbatim in native data. This merely factors a common
// directory prefix out of a complete, newline-delimited path listing.
fn compact_stdout_line_paths(ending: &'static str, lines: &[&str]) -> Option<Value> {
    fn parts(line: &str) -> Option<(&str, &str)> {
        let at = line.rfind(['/', '\\'])?;
        let (dir, name) = line.split_at(at + 1);
        if name.is_empty() || !name.contains('.') || name.contains([':', '\t']) {
            return None;
        }
        // Avoid classifying diagnostic prose or grep hits as file names.
        let path = if line.as_bytes().get(1) == Some(&b':') { &line[2..] } else { line };
        (!path.contains([':', '\t'])).then_some((dir, name))
    }
    let mut parents = Vec::new();
    let mut dictionary = std::collections::HashMap::new();
    let mut entries = Vec::with_capacity(lines.len());
    for &line in lines {
        let (parent, name) = parts(line)?;
        let index = *dictionary.entry(parent).or_insert_with(|| {
            let index = parents.len();
            parents.push(parent);
            index
        });
        entries.push((index, name));
    }
    Some(serde_json::json!({"stdout_path_lines":{
        "line_ending": ending, "ends_with_line_ending": true,
        "directory_prefixes": parents, "directory_index_and_basename": entries,
    }}))
}

// Match only complete path:decimal:text rows. Keep every delimiter, the
// exact decimal spelling, line order and text after the second colon.
fn compact_stdout_search_hits(ending: &'static str, lines: &[&str]) -> Option<Value> {
    let mut paths = Vec::new();
    let mut dictionary = std::collections::HashMap::new();
    let mut rows = Vec::with_capacity(lines.len());
    for &line in lines {
        // A leading Windows drive colon cannot delimit a line number.
        let offset = if line.as_bytes().get(1) == Some(&b':') { 2 } else { 0 };
        let separator = offset + line[offset..].find(':')?;
        let path = &line[..separator];
        let (number, text) = line[separator + 1..].split_once(':')?;
        if !path.contains(['/', '\\']) || path.contains('\t')
            || number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        let index = *dictionary.entry(path).or_insert_with(|| {
            let index = paths.len();
            paths.push(path);
            index
        });
        rows.push((index, number, text));
    }
    Some(serde_json::json!({"stdout_numbered_hits":{
        "line_ending": ending, "ends_with_line_ending": true,
        "paths": paths, "path_index_line_number_and_text": rows,
    }}))
}

// These are display codecs for complete Git row shapes, not claims about
// which executable ran. Ambiguous/multiline paths and partial output keep
// their ordinary presentation.
enum GitStdoutLayout {
    ShortStatus,
    NameStatus,
    Numstat,
}

impl GitStdoutLayout {
    fn columns<'a>(&self, line: &'a str) -> Option<(&'a str, &'a str)> {
        let status = |byte| b" MADRCUT?!XB".contains(&byte);
        let decimal = |s: &str| !s.is_empty() && s.bytes().all(|byte| byte.is_ascii_digit());
        let path_start = match self {
            Self::ShortStatus => {
                let [a, b, b' ', ..] = line.as_bytes() else { return None; };
                if !status(*a) || !status(*b) || (*a == b' ' && *b == b' ') { return None; }
                3
            }
            Self::NameStatus => {
                let (tag, _) = line.split_once('\t')?;
                let (first, suffix) = tag.as_bytes().split_first()?;
                if !b"MADRCUTXB".contains(first)
                    || (!suffix.is_empty() && (!b"RCM".contains(first) || !suffix.iter().all(u8::is_ascii_digit)))
                {
                    return None;
                }
                tag.len() + 1
            }
            Self::Numstat => {
                let (added, rest) = line.split_once('\t')?;
                let (removed, _) = rest.split_once('\t')?;
                if !(decimal(added) && decimal(removed) || added == "-" && removed == "-") {
                    return None;
                }
                added.len() + removed.len() + 2
            }
        };
        let (prefix, path) = line.split_at(path_start);
        (!path.is_empty() && !path.contains('\t') && !path.contains(" -> ")).then_some((prefix, path))
    }

    fn label(&self) -> &'static str {
        match self {
            Self::ShortStatus => "short_status",
            Self::NameStatus => "name_status",
            Self::Numstat => "numstat",
        }
    }
}

fn compact_stdout_git_rows(
    ending: &'static str,
    lines: &[&str],
    layout: GitStdoutLayout,
) -> Option<Value> {
    fn intern<'a>(
        key: &'a str,
        lookup: &mut std::collections::HashMap<&'a str, usize>,
        values: &mut Vec<&'a str>,
    ) -> usize {
        *lookup.entry(key).or_insert_with(|| {
            let index = values.len();
            values.push(key);
            index
        })
    }
    let (mut prefix_indices, mut dir_indices) = (std::collections::HashMap::new(), std::collections::HashMap::new());
    let (mut prefixes, mut directories) = (Vec::new(), Vec::new());
    let mut rows = Vec::with_capacity(lines.len());
    for &line in lines {
        let (prefix, path) = layout.columns(line)?;
        let name_start = path.rfind(['/', '\\']).map_or(0, |offset| offset + 1);
        let (directory, basename) = path.split_at(name_start);
        if basename.is_empty() { return None; }
        let prefix_index = intern(prefix, &mut prefix_indices, &mut prefixes);
        let directory_index = intern(directory, &mut dir_indices, &mut directories);
        rows.push((prefix_index, directory_index, basename));
    }
    Some(serde_json::json!({"stdout_git_rows":{
        "layout": layout.label(), "line_ending": ending, "ends_with_line_ending": true,
        "row_prefixes": prefixes, "directory_prefixes": directories,
        "prefix_index_directory_index_and_basename": rows,
    }}))
}

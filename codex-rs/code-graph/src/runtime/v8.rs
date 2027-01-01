//! Reads the files Node writes for NODE_V8_COVERAGE, which count ranges of source offsets.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IgnoredAny;

use super::Count;
use super::CoverageFormat;
use super::CoverageReport;
use super::FileExecution;
use super::FunctionExecution;
use super::RuntimeEvidenceError;
use super::malformed_json;
use super::script_comments;
use super::source_path;

const BYTE_ORDER_MARK: char = '\u{feff}';
const SOURCE_URL: &str = "\n\n//# sourceURL=";

#[derive(Deserialize)]
struct Dump {
    result: Vec<Script>,
    #[serde(default, rename = "source-map-cache")]
    source_maps: BTreeMap<String, IgnoredAny>,
}

#[derive(Deserialize)]
struct Script {
    url: String,
    #[serde(default)]
    functions: Vec<Function>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Function {
    #[serde(default)]
    function_name: String,
    #[serde(default)]
    ranges: Vec<Range>,
}

/// Offsets are UTF-16 code units into the script.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Range {
    start_offset: Count,
    end_offset: Count,
    count: Count,
}

pub(super) fn parse(
    text: &str,
    read_source: &dyn Fn(&str) -> Option<String>,
) -> Result<CoverageReport, RuntimeEvidenceError> {
    let dump: Dump =
        serde_json::from_str(text).map_err(|error| malformed_json("V8 coverage", &error))?;
    let mut report = CoverageReport::new(CoverageFormat::V8);
    let mut files = Vec::new();
    for script in dump.result {
        // Node's own modules, and code from `eval`, `vm` and WebAssembly, are not source files.
        let path = match source_path::from_file_url(&script.url) {
            Some(path) => path,
            None if source_path::is_absolute(&script.url) => script.url.clone(),
            None => {
                if script.url.starts_with("http") {
                    report.skip(format!("{}: not a local file", script.url));
                }
                continue;
            }
        };
        let Some(source) = read_source(&path) else {
            report.skip(format!(
                "{path}: its source could not be read, and V8 only reports offsets"
            ));
            continue;
        };
        let has_map = dump.source_maps.contains_key(&script.url);
        let Some((source, first_offset)) = align(&source, &script) else {
            let reason = if has_map {
                "a loader compiled it in memory"
            } else {
                "it changed since the run"
            };
            report.skip(format!("{path}: the offsets do not fit the file, {reason}"));
            continue;
        };
        if has_map {
            report.skip(format!("{path}: generated code; its source map is not applied, so the originals have no facts"));
        }
        files.push(execution(path, source, first_offset, &script.functions));
    }
    report.add_files(files);
    Ok(report)
}

/// The source as V8 saw it and the offset of its first character, or `None` when the source
/// is not the one that ran. Node keeps a byte order mark for some module kinds only, and the
/// caller may have removed it, so the length of the whole script decides.
fn align<'a>(source: &'a str, script: &Script) -> Option<(&'a str, u64)> {
    let units = source.encode_utf16().count() as u64;
    let Some(whole) = whole_script(&script.functions) else {
        let end = script
            .functions
            .iter()
            .flat_map(|function| &function.ranges)
            .map(|range| range.end_offset.0)
            .max();
        return (end.unwrap_or(0) <= units).then_some((source, 0));
    };
    let length = whole.end_offset.0;
    match source.strip_prefix(BYTE_ORDER_MARK) {
        _ if length == units => Some((source, 0)),
        Some(unmarked) if units - 1 == length => Some((unmarked, 0)),
        None if units + 1 == length => Some((source, 1)),
        // Node blanks out the types of TypeScript in place and names the file at the end.
        _ if units + (SOURCE_URL.len() + script.url.len()) as u64 == length => Some((source, 0)),
        _ => None,
    }
}

/// The range of the code outside functions, which V8 reports as an unnamed first function.
fn whole_script(functions: &[Function]) -> Option<Range> {
    let first = functions
        .first()
        .filter(|first| first.function_name.is_empty())?;
    first
        .ranges
        .first()
        .copied()
        .filter(|range| range.start_offset.0 == 0)
}

fn execution(
    path: String,
    source: &str,
    first_offset: u64,
    functions: &[Function],
) -> FileExecution {
    let mut ranges: Vec<Range> = functions
        .iter()
        .flat_map(|function| &function.ranges)
        .copied()
        .collect();
    // Enclosing ranges first. The sort is stable, so of two equal ranges the later one is inside.
    ranges.sort_by_key(|range| (range.start_offset.0, Reverse(range.end_offset.0)));
    let mut ranges = ranges.into_iter().peekable();
    let mut open: Vec<Range> = Vec::new();
    let comments = script_comments::spans(source);
    let mut comments = comments.iter().peekable();

    let mut lines = BTreeMap::new();
    let mut line_offsets = Vec::new();
    let mut offset = first_offset;
    let mut byte = 0;
    for (line, text) in (1_u32..).zip(source.split_inclusive('\n')) {
        line_offsets.push(offset);
        let mut highest = 0;
        let mut holds_code = false;
        for character in text.chars() {
            while open
                .last()
                .is_some_and(|range| range.end_offset.0 <= offset)
            {
                open.pop();
            }
            while let Some(range) = ranges.next_if(|range| range.start_offset.0 <= offset) {
                if range.end_offset.0 > offset {
                    open.push(range);
                }
            }
            while comments.next_if(|comment| comment.end <= byte).is_some() {}
            let in_comment = comments
                .peek()
                .is_some_and(|comment| comment.contains(&byte));
            if !in_comment && !character.is_whitespace() && character != BYTE_ORDER_MARK {
                highest = open.last().map_or(0, |range| range.count.0).max(highest);
                // A line that only closes what others opened does nothing of its own.
                holds_code |= !matches!(character, '{' | '}' | '(' | ')' | '[' | ']' | ';' | ',');
            }
            offset += character.len_utf16() as u64;
            byte += character.len_utf8();
        }
        if holds_code {
            lines.insert(line, highest);
        }
    }

    let own_functions = functions
        .iter()
        .skip(usize::from(whole_script(functions).is_some()));
    let functions = own_functions
        .filter_map(|function| {
            let range = function.ranges.first()?;
            let name = function.function_name.as_str();
            let accessor = name
                .strip_prefix("get ")
                .or_else(|| name.strip_prefix("set "));
            Some(FunctionExecution {
                name: accessor.unwrap_or(name).to_owned(),
                line: u32::try_from(
                    line_offsets.partition_point(|start| *start <= range.start_offset.0),
                )
                .unwrap_or(0),
                count: range.count.0,
            })
        })
        .collect();
    FileExecution {
        path,
        lines,
        functions,
    }
}

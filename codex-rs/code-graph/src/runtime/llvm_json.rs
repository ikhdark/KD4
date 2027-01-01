//! Reads `llvm-cov export` JSON, which is also what `cargo llvm-cov --json` writes.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde::de::SeqAccess;

use super::Count;
use super::CoverageFormat;
use super::CoverageReport;
use super::FileExecution;
use super::FunctionExecution;
use super::RuntimeEvidenceError;
use super::malformed_json;
use super::symbol_name;

/// A short corrupt report can claim billions of lines, so the whole report shares one limit.
const MAX_LINES: usize = 5_000_000;

#[derive(Deserialize)]
struct Export {
    data: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    #[serde(default)]
    files: Vec<File>,
    #[serde(default)]
    functions: Vec<Function>,
}

#[derive(Deserialize)]
struct File {
    filename: String,
    segments: Option<Vec<Segment>>,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    #[serde(default)]
    count: Count,
    #[serde(default)]
    filenames: Vec<String>,
    /// Line start, column start, line end, column end, count, file, expanded file, kind.
    #[serde(default)]
    regions: Vec<Vec<Count>>,
}

/// A point from which a new count applies, until the next segment.
#[derive(Clone, Copy)]
struct Segment {
    line: u32,
    count: u64,
    has_count: bool,
    is_entry: bool,
    is_gap: bool,
}

impl Segment {
    fn starts_region(&self) -> bool {
        self.has_count && self.is_entry && !self.is_gap
    }
}

impl<'de> Deserialize<'de> for Segment {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Segment;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a segment [line, column, count, has_count, is_region_entry, is_gap]",
                )
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut fields: A) -> Result<Segment, A::Error> {
                let line = fields
                    .next_element::<Count>()?
                    .unwrap_or_default()
                    .as_line();
                fields.next_element::<IgnoredAny>()?;
                let segment = Segment {
                    line,
                    count: fields.next_element::<Count>()?.unwrap_or_default().0,
                    has_count: fields.next_element()?.unwrap_or(false),
                    is_entry: fields.next_element()?.unwrap_or(false),
                    // Absent before LLVM 12.
                    is_gap: fields.next_element()?.unwrap_or(false),
                };
                while fields.next_element::<IgnoredAny>()?.is_some() {}
                Ok(segment)
            }
        }
        deserializer.deserialize_seq(Visitor)
    }
}

pub(super) fn parse(text: &str) -> Result<CoverageReport, RuntimeEvidenceError> {
    let export: Export =
        serde_json::from_str(text).map_err(|error| malformed_json("llvm-cov JSON", &error))?;
    let mut report = CoverageReport::new(CoverageFormat::LlvmJson);
    let mut lines_left = MAX_LINES;
    for unit in export.data {
        let mut functions: HashMap<String, Vec<FunctionExecution>> = HashMap::new();
        for function in unit.functions {
            let line = first_line(&function.regions);
            if let Some(path) = function.filenames.into_iter().next() {
                let name = symbol_name::readable(&function.name);
                functions.entry(path).or_default().push(FunctionExecution {
                    name,
                    line,
                    count: function.count.0,
                });
            }
        }
        let mut files = Vec::with_capacity(unit.files.len());
        for file in unit.files {
            let Some(segments) = file.segments else {
                report.skip(format!(
                    "{}: only a summary; export without --summary-only",
                    file.filename
                ));
                continue;
            };
            let Some(lines) = line_counts(segments, &mut lines_left) else {
                report.skip(format!(
                    "{}: the report covers more than {MAX_LINES} lines",
                    file.filename
                ));
                continue;
            };
            let functions = functions.remove(&file.filename).unwrap_or_default();
            files.push(FileExecution {
                path: file.filename,
                lines,
                functions,
            });
        }
        report.add_files(files);
    }
    Ok(report)
}

/// The first line of the function's own code; regions of other files are macro expansions.
fn first_line(regions: &[Vec<Count>]) -> u32 {
    let own = regions
        .iter()
        .filter(|region| region.get(5).is_none_or(|file| file.0 == 0));
    own.filter_map(|region| region.first())
        .map(|line| line.as_line())
        .min()
        .unwrap_or(0)
}

/// `None` when the lines left in the limit do not suffice.
fn line_counts(mut segments: Vec<Segment>, lines_left: &mut usize) -> Option<BTreeMap<u32, u64>> {
    segments.sort_by_key(|segment| segment.line);
    let mut lines = BTreeMap::new();
    let mut wrapped: Option<Segment> = None;
    let mut rest = segments.as_slice();
    while let Some(next) = rest.first() {
        // Lines without segments belong to the region that the last segment opened.
        if let Some(open) = wrapped.filter(|open| open.has_count) {
            let between = open.line.saturating_add(1)..next.line;
            *lines_left = lines_left.checked_sub(between.len())?;
            lines.extend(between.map(|line| (line, open.count)));
        }
        let (here, after) =
            rest.split_at(rest.partition_point(|segment| segment.line == next.line));
        if let Some(count) = line_count(here, wrapped) {
            *lines_left = lines_left.checked_sub(1)?;
            lines.insert(next.line, count);
        }
        wrapped = here.last().copied();
        rest = after;
    }
    lines.remove(&0);
    Some(lines)
}

/// The rule of `LineCoverageStats` in LLVM: the region that reaches into the line, or the
/// highest count of the regions that start on it. `None` when the line holds no code.
fn line_count(segments: &[Segment], wrapped: Option<Segment>) -> Option<u64> {
    let started = segments
        .iter()
        .filter(|segment| segment.starts_region())
        .map(|segment| segment.count)
        .max();
    let skipped_region_starts = segments
        .first()
        .is_some_and(|first| !first.has_count && first.is_entry);
    let reaches_in = wrapped.filter(|wrapped| wrapped.has_count);
    let mapped = (!skipped_region_starts && (reaches_in.is_some() || started.is_some()))
        || segments
            .iter()
            .any(|segment| segment.is_entry && segment.has_count);
    mapped.then(|| {
        wrapped
            .map_or(0, |wrapped| wrapped.count)
            .max(started.unwrap_or(0))
    })
}

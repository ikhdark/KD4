//! Coverage reports of a real run as facts per source file, whichever tool wrote the report.

mod cobertura;
mod coverage_py;
mod lcov;
mod llvm_json;
mod script_comments;
mod source_path;
mod stack_trace;
mod symbol_name;
mod v8;

pub use stack_trace::StackFrame;
pub use stack_trace::StackTrace;
pub use stack_trace::parse_stack_traces;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;

use serde::Deserialize;
use serde::de::IgnoredAny;

const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SKIPPED_NOTES: usize = 20;
/// How far into a text an lcov `SF:` record may first appear.
const LCOV_PROBE_LINES: usize = 1_000;
const SNIPPET_CHARS: usize = 60;

/// What one run recorded about one source file.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FileExecution {
    /// The path as the report wrote it, or the native form of its `file:` URL.
    pub path: String,
    /// One-based line to times executed; 0 is a line that can run and did not.
    /// Formats that only know whether a line ran use 1.
    pub lines: BTreeMap<u32, u64>,
    /// Ordered by line.
    pub functions: Vec<FunctionExecution>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FunctionExecution {
    /// The function's own name without its module, type or generic arguments; empty when anonymous.
    pub name: String,
    pub line: u32,
    pub count: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageFormat {
    Lcov,
    LlvmJson,
    V8,
    CoveragePy,
    Cobertura,
}

impl fmt::Display for CoverageFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Lcov => "lcov",
            Self::LlvmJson => "llvm-cov JSON",
            Self::V8 => "V8 coverage",
            Self::CoveragePy => "coverage.py JSON",
            Self::Cobertura => "Cobertura XML",
        })
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageReport {
    pub format: CoverageFormat,
    pub files: Vec<FileExecution>,
    /// Entries that could not be used, with why; the first few only.
    pub skipped: Vec<String>,
    pub skipped_count: usize,
}

impl CoverageReport {
    fn new(format: CoverageFormat) -> Self {
        Self {
            format,
            files: Vec::new(),
            skipped: Vec::new(),
            skipped_count: 0,
        }
    }

    fn skip(&mut self, note: String) {
        self.skipped_count += 1;
        if self.skipped.len() < MAX_SKIPPED_NOTES && !self.skipped.contains(&note) {
            self.skipped.push(note);
        }
    }

    /// Adds counts to the files already here; spellings of one path meet in one entry.
    fn add_files(&mut self, files: Vec<FileExecution>) {
        let mut by_path: HashMap<String, usize> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| (source_path::key(&file.path), index))
            .collect();
        let mut touched = HashSet::new();
        for file in files {
            let index = *by_path
                .entry(source_path::key(&file.path))
                .or_insert(self.files.len());
            touched.insert(index);
            if let Some(known) = self.files.get_mut(index) {
                for (line, count) in file.lines {
                    add_line(&mut known.lines, line, count);
                }
                known.functions.extend(file.functions);
            } else {
                self.files.push(file);
            }
        }
        for index in touched {
            if let Some(file) = self.files.get_mut(index) {
                combine_functions(&mut file.functions);
            }
        }
    }
}

/// Why a file could not be used as evidence of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeEvidenceError {
    Empty,
    TooLarge {
        bytes: usize,
    },
    /// Raw data that its own tool has to turn into a report first.
    NeedsConversion {
        found: &'static str,
        command: &'static str,
    },
    Unrecognized {
        starts_with: String,
    },
    Malformed {
        /// What the content claims to be.
        format: &'static str,
        /// What is wrong and where.
        detail: String,
    },
}

impl fmt::Display for RuntimeEvidenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str(
                "the coverage report is empty: the run may have ended before it wrote one",
            ),
            Self::TooLarge { bytes } => write!(
                formatter,
                "the coverage report has {bytes} bytes and the limit is {MAX_INPUT_BYTES} (64 MiB); \
                 export fewer source files or split the report"
            ),
            Self::NeedsConversion { found, command } => {
                write!(
                    formatter,
                    "this is {found}, not a report; convert it with {command} and pass the result"
                )
            }
            Self::Unrecognized { starts_with } => write!(
                formatter,
                "unrecognized coverage format, starting with {starts_with:?}. Accepted: lcov, \
                 llvm-cov export JSON (`cargo llvm-cov --json`), NODE_V8_COVERAGE files, \
                 coverage.py JSON (`coverage json`) and Cobertura XML. Most other tools can write lcov"
            ),
            Self::Malformed { format, detail } => write!(formatter, "malformed {format}: {detail}"),
        }
    }
}

impl std::error::Error for RuntimeEvidenceError {}

/// Reads one report. `read_source` returns the current text of a path named in the report;
/// V8 reports offsets and needs it, and Cobertura uses it to choose between source roots.
pub fn parse_coverage(
    bytes: &[u8],
    read_source: &dyn Fn(&str) -> Option<String>,
) -> Result<CoverageReport, RuntimeEvidenceError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(RuntimeEvidenceError::TooLarge { bytes: bytes.len() });
    }
    if let Some(error) = raw_data(bytes) {
        return Err(error);
    }
    let text = decode(bytes);
    let text = text.trim_start();
    match detect(text)? {
        CoverageFormat::Lcov => Ok(lcov::parse(text)),
        CoverageFormat::LlvmJson => llvm_json::parse(text),
        CoverageFormat::V8 => v8::parse(text, read_source),
        CoverageFormat::CoveragePy => coverage_py::parse(text),
        CoverageFormat::Cobertura => cobertura::parse(text, read_source),
    }
}

/// Add a second report of the same run (several V8 processes, several lcov files).
pub fn merge(into: &mut CoverageReport, other: CoverageReport) {
    into.add_files(other.files);
    // Notes past the limit are only counted, so the counts add up and the notes need not.
    into.skipped_count += other.skipped_count;
    for note in other.skipped {
        if into.skipped.len() < MAX_SKIPPED_NOTES && !into.skipped.contains(&note) {
            into.skipped.push(note);
        }
    }
}

fn raw_data(bytes: &[u8]) -> Option<RuntimeEvidenceError> {
    const LLVM_COMMAND: &str = "`cargo llvm-cov --json --output-path <file>`, or \
        `llvm-profdata merge <profraw files> -o <profdata>` and then \
        `llvm-cov export <binary> -instr-profile=<profdata>`";
    let (found, command) = match bytes {
        // The magic number is the same word in either byte order, for 64-bit and 32-bit targets.
        [0x81, b'r' | b'R', b'f', b'o', b'r', b'p', b'l', 0xff, ..]
        | [0xff, b'l', b'p', b'r', b'o', b'f', b'r' | b'R', 0x81, ..] => {
            ("a raw LLVM profile (.profraw)", LLVM_COMMAND)
        }
        [0xff, b'l', b'p', b'r', b'o', b'f', b'i', 0x81, ..] => {
            ("an indexed LLVM profile (.profdata)", LLVM_COMMAND)
        }
        _ if bytes.starts_with(b"SQLite format 3\0") => (
            "an SQLite database such as coverage.py's .coverage",
            "`coverage json -o <file>`",
        ),
        _ => return None,
    };
    Some(RuntimeEvidenceError::NeedsConversion { found, command })
}

/// Windows PowerShell 5.1 redirects to UTF-16, so reports arrive in that encoding too.
fn decode(bytes: &[u8]) -> Cow<'_, str> {
    let wide = |units: &[u8], join: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = units
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| join(*pair))
            .collect();
        Cow::Owned(String::from_utf16_lossy(&units))
    };
    match bytes {
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest),
        _ => String::from_utf8_lossy(bytes),
    }
}

fn detect(text: &str) -> Result<CoverageFormat, RuntimeEvidenceError> {
    match text.as_bytes().first() {
        None => Err(RuntimeEvidenceError::Empty),
        Some(b'{') => detect_json(text),
        Some(b'<') => Ok(CoverageFormat::Cobertura),
        Some(_)
            if text
                .lines()
                .take(LCOV_PROBE_LINES)
                .any(|line| line.starts_with("SF:")) =>
        {
            Ok(CoverageFormat::Lcov)
        }
        Some(_) => Err(unrecognized(text)),
    }
}

fn detect_json(text: &str) -> Result<CoverageFormat, RuntimeEvidenceError> {
    #[derive(Deserialize)]
    struct TopLevel {
        data: Option<IgnoredAny>,
        result: Option<IgnoredAny>,
        files: Option<IgnoredAny>,
        meta: Option<IgnoredAny>,
    }
    let keys: TopLevel =
        serde_json::from_str(text).map_err(|error| malformed_json("JSON", &error))?;
    if keys.data.is_some() {
        Ok(CoverageFormat::LlvmJson)
    } else if keys.result.is_some() {
        Ok(CoverageFormat::V8)
    } else if keys.files.is_some() && keys.meta.is_some() {
        Ok(CoverageFormat::CoveragePy)
    } else {
        Err(unrecognized(text))
    }
}

fn unrecognized(text: &str) -> RuntimeEvidenceError {
    RuntimeEvidenceError::Unrecognized {
        starts_with: text.chars().take(SNIPPET_CHARS).collect(),
    }
}

fn malformed_json(format: &'static str, error: &serde_json::Error) -> RuntimeEvidenceError {
    let hint = if error.is_eof() {
        "; the file ends early, so the run may have been cut off"
    } else {
        ""
    };
    RuntimeEvidenceError::Malformed {
        format,
        detail: format!("{error}{hint}"),
    }
}

fn add_line(lines: &mut BTreeMap<u32, u64>, line: u32, count: u64) {
    if line > 0 {
        let known = lines.entry(line).or_default();
        *known = known.saturating_add(count);
    }
}

/// Some writers emit negative or fractional counts.
fn parse_count(text: &str) -> Option<u64> {
    let text = text.trim();
    text.parse()
        .ok()
        .or_else(|| text.parse::<f64>().ok().map(|value| value as u64))
}

/// Generic instances, and one function seen by several test binaries, are one function.
fn combine_functions(functions: &mut Vec<FunctionExecution>) {
    functions.sort_by(|left, right| (left.line, &left.name).cmp(&(right.line, &right.name)));
    functions.dedup_by(|next, kept| {
        let same = next.line == kept.line && next.name == kept.name;
        if same {
            kept.count = kept.count.saturating_add(next.count);
        }
        same
    });
}

/// A number written as an integer or a float; negative ones count as 0.
#[derive(Clone, Copy, Debug, Default)]
struct Count(u64);

impl Count {
    fn as_line(self) -> u32 {
        u32::try_from(self.0).unwrap_or(0)
    }
}

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Count;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number")
            }

            fn visit_u64<E>(self, value: u64) -> Result<Count, E> {
                Ok(Count(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Count, E> {
                Ok(Count(u64::try_from(value).unwrap_or(0)))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Count, E> {
                Ok(Count(value as u64))
            }
        }
        // `deserialize_any` would hand over a map under serde_json's arbitrary_precision.
        deserializer.deserialize_f64(Visitor)
    }
}

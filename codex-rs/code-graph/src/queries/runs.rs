//! Lays what a real run recorded over the graph: which functions ran, and where it failed.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use super::cap;
use super::changed_symbols::ChangeKind;
use super::changed_symbols::ChangedFiles;
use super::changed_symbols::compare;
use super::is_zero;
use super::select::at_line;
use super::select::file_index;
use super::select::in_path;
use super::sites::label;
use crate::graph::Graph;
use crate::graph::Sym;
use crate::index::Index;
use crate::index::relative;
use crate::runtime::CoverageFormat;
use crate::runtime::CoverageReport;
use crate::runtime::FileExecution;
use crate::runtime::RuntimeEvidenceError;
use crate::runtime::merge;
use crate::runtime::parse_coverage;
use crate::runtime::parse_stack_traces;

const ROWS: usize = 80;
const FRAMES: usize = 24;
const TRACES: usize = 8;
const COMPARE_LIMIT: Duration = Duration::from_secs(5);

#[derive(serde::Serialize)]
pub struct Executed {
    pub format: CoverageFormat,
    /// Files of the report that the index knows.
    pub files: usize,
    pub functions_run: usize,
    pub functions_not_run: usize,
    /// With a change: what the run says about each changed function.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<ChangedRun>,
    /// Functions of the report's files that never ran.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub not_run_omitted: usize,
    /// Files of the report outside the index: dependencies, or another checkout.
    #[serde(skip_serializing_if = "is_zero")]
    pub files_outside_index: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct ChangedRun {
    /// `function path:line`, with lines of it that can run and did not.
    pub run: Vec<String>,
    pub not_run: Vec<String>,
    /// The report says nothing about these: not built into the program, or not instrumented.
    pub not_in_report: Vec<String>,
    /// Changed files that are not indexed, not readable as text, or changed again meanwhile.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files_not_compared: Vec<String>,
}

impl ChangedRun {
    fn is_empty(&self) -> bool {
        self.run.is_empty() && self.not_run.is_empty() && self.not_in_report.is_empty()
    }
}

pub fn executed(
    index: &Index,
    graph: &Graph,
    reports: &[Vec<u8>],
    changed: Option<&ChangedFiles>,
    paths: &[String],
) -> Result<Executed, RuntimeEvidenceError> {
    let read = |path: &str| std::fs::read_to_string(path).or_else(|_| std::fs::read_to_string(index.root().join(path))).ok();
    let mut merged: Option<CoverageReport> = None;
    for report in reports {
        let report = parse_coverage(report, &read)?;
        match &mut merged {
            Some(merged) => merge(merged, report),
            None => merged = Some(report),
        }
    }
    let Some(report) = merged else { return Err(RuntimeEvidenceError::Empty) };
    let mut outside = 0;
    let mut by_file: BTreeMap<u32, &FileExecution> = BTreeMap::new();
    for file in &report.files {
        match locate(index.root(), graph, &file.path) {
            Some(known) => {
                by_file.insert(known, file);
            }
            None => outside += 1,
        }
    }
    let mut run = 0;
    let mut not_run = Vec::new();
    let mut state = BTreeMap::new();
    for (&file, execution) in &by_file {
        let file = &graph.files[file as usize];
        for sym in graph.symbols_of(file).filter(|sym| graph.symbol(*sym).kind.is_callable()) {
            let Some(ran) = ran(graph, sym, execution) else { continue };
            state.insert(sym, ran);
            if ran {
                run += 1;
            } else if paths.is_empty() || paths.iter().any(|path| in_path(&file.path, path)) {
                not_run.push(label(graph, sym));
            }
        }
    }
    let functions_not_run = state.values().filter(|ran| !**ran).count();
    let changed = changed.map(|changed| changed_run(graph, changed, &by_file, &state));
    // The changed functions are what is asked about, unless nothing changed or paths are given.
    if paths.is_empty() && changed.as_ref().is_some_and(|changed| !changed.is_empty()) {
        not_run.clear();
    }
    let not_run_omitted = cap(&mut not_run, ROWS);
    Ok(Executed {
        format: report.format,
        files: by_file.len(),
        functions_run: run,
        functions_not_run,
        changed,
        not_run,
        not_run_omitted,
        files_outside_index: outside,
        skipped: report.skipped,
    })
}

/// The indexed file behind a path that a tool wrote, on this or another machine.
fn locate(root: &Path, graph: &Graph, path: &str) -> Option<u32> {
    let native = dunce::canonicalize(path).ok();
    let inside = native.as_deref().and_then(|path| relative(root, path));
    match inside {
        Some(path) => file_index(graph, &path),
        // An existing file elsewhere is not the file of the same name here.
        None if native.is_some() && Path::new(path).is_absolute() => None,
        None => file_index(graph, path),
    }
}

/// Lines of the function itself, without those of functions declared inside it.
fn own_lines(graph: &Graph, sym: Sym) -> impl Fn(u32) -> bool {
    let symbol = graph.symbol(sym);
    let (start, end) = (symbol.name_line, symbol.end_line);
    let nested: Vec<(u32, u32)> = graph
        .symbols_of(graph.file(sym))
        .filter(|inner| *inner != sym && graph.symbol(*inner).kind.is_callable())
        .map(|inner| (graph.symbol(inner).start_line, graph.symbol(inner).end_line))
        .filter(|(inner_start, inner_end)| *inner_start > start && *inner_end <= end)
        .collect();
    move |line| start <= line && line <= end && !nested.iter().any(|(from, to)| *from <= line && line <= *to)
}

/// `None` when the report knows nothing about the function.
fn ran(graph: &Graph, sym: Sym, execution: &FileExecution) -> Option<bool> {
    let symbol = graph.symbol(sym);
    let name = graph.name(sym);
    let counted = execution
        .functions
        .iter()
        .filter(|function| {
            function.name == name && symbol.start_line <= function.line && function.line <= symbol.end_line
        })
        .map(|function| function.count)
        .max();
    if let Some(count) = counted {
        return Some(count > 0);
    }
    let own = own_lines(graph, sym);
    // Loading a module runs the line that declares a function, not the function.
    let mut lines = execution
        .lines
        .range(symbol.name_line..=symbol.end_line)
        .filter(|(line, _)| own(**line) && (**line > symbol.name_line || symbol.name_line == symbol.end_line))
        .peekable();
    lines.peek()?;
    Some(lines.any(|(_, count)| *count > 0))
}

fn changed_run(
    graph: &Graph,
    changed: &ChangedFiles,
    by_file: &BTreeMap<u32, &FileExecution>,
    state: &BTreeMap<Sym, bool>,
) -> ChangedRun {
    let deadline = Instant::now() + COMPARE_LIMIT;
    let mut answer = ChangedRun {
        run: Vec::new(),
        not_run: Vec::new(),
        not_in_report: Vec::new(),
        files_not_compared: changed.unreadable.clone(),
    };
    for file in &changed.files {
        let Some(compared) = compare(file, deadline).filter(|compared| compared.is_current(graph, &file.path)) else {
            answer.files_not_compared.push(file.path.clone());
            continue;
        };
        for change in &compared.changes {
            if change.kind == ChangeKind::Removed || !change.symbol_kind.is_callable() {
                continue;
            }
            let Some(sym) = compared.current(graph, &file.path, change.local) else { continue };
            match state.get(&sym) {
                Some(true) => {
                    let missed = by_file.get(&graph.file_of[sym as usize]).map(|execution| missed(graph, sym, execution));
                    let missed = missed.filter(|missed| !missed.is_empty());
                    answer.run.push(match missed {
                        Some(missed) => format!("{}; lines not run: {missed}", label(graph, sym)),
                        None => label(graph, sym),
                    });
                }
                Some(false) => answer.not_run.push(label(graph, sym)),
                None => answer.not_in_report.push(label(graph, sym)),
            }
        }
    }
    answer
}

/// Lines that can run and did not, as ranges. Lines the report does not count join a range.
fn missed(graph: &Graph, sym: Sym, execution: &FileExecution) -> String {
    let symbol = graph.symbol(sym);
    let own = own_lines(graph, sym);
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let mut open = false;
    for (&line, &count) in execution.lines.range(symbol.name_line..=symbol.end_line) {
        if !own(line) {
            continue;
        }
        if count > 0 {
            open = false;
        } else if let Some(last) = ranges.last_mut().filter(|_| open) {
            last.1 = line;
        } else {
            ranges.push((line, line));
            open = true;
        }
    }
    let omitted = cap(&mut ranges, FRAMES);
    let mut text = ranges
        .into_iter()
        .map(|(from, to)| if from == to { from.to_string() } else { format!("{from}-{to}") })
        .collect::<Vec<_>>()
        .join(",");
    if omitted > 0 {
        text.push_str(&format!(" and {omitted} more ranges"));
    }
    text
}

#[derive(serde::Serialize)]
pub struct Failure {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Innermost first. Frames in the index name the symbol and show the line.
    pub frames: Vec<Frame>,
    #[serde(skip_serializing_if = "is_zero")]
    pub frames_omitted: usize,
    /// Frames of code outside the index.
    #[serde(skip_serializing_if = "is_zero")]
    pub frames_outside_index: usize,
}

#[derive(serde::Serialize)]
pub struct Frame {
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub code: String,
}

/// The stack traces in some command output, as code of this tree.
pub fn failures(index: &Index, graph: &Graph, text: &str) -> Vec<Failure> {
    let mut sources: BTreeMap<u32, String> = BTreeMap::new();
    parse_stack_traces(text)
        .into_iter()
        .take(TRACES)
        .map(|trace| {
            let mut frames = Vec::new();
            let mut outside = 0;
            for frame in trace.frames {
                let Some(file) = locate(index.root(), graph, &frame.path) else {
                    outside += 1;
                    continue;
                };
                let path = &graph.files[file as usize].path;
                let source = sources.entry(file).or_insert_with(|| {
                    std::fs::read_to_string(index.root().join(&**path)).unwrap_or_default()
                });
                let code = source.lines().nth(frame.line.saturating_sub(1) as usize).unwrap_or_default();
                frames.push(Frame {
                    at: format!("{path}:{}", frame.line),
                    symbol: at_line(graph, file, frame.line).map(|sym| graph.qualified_name(sym)).or(frame.function),
                    code: crate::facts::one_line(code, 200).to_string(),
                });
            }
            let frames_omitted = cap(&mut frames, FRAMES);
            Failure { message: trace.message, frames, frames_omitted, frames_outside_index: outside }
        })
        .collect()
}

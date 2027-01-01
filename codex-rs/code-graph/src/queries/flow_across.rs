//! Follows a value through the statements of a function and across its callers and callees.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_tool_artifacts::source::code_sections::parse_source;
use codex_tool_artifacts::source::code_sections::source_kind;

use super::cap;
use super::is_zero;
use super::select::SelectError;
use super::select::file_index;
use super::sites::Role as SiteRole;
use super::sites::label;
use super::sites::sites;
use crate::facts::ReferenceKind;
use crate::flow::Access;
use crate::flow::CallRole;
use crate::flow::Direction;
use crate::flow::FlowError;
use crate::flow::Seed;
use crate::flow::Slice;
use crate::flow::Step;
use crate::flow::slice;
use crate::graph::Confidence;
use crate::graph::Graph;
use crate::graph::Sym;
use crate::index::Index;

const LIMIT: Duration = Duration::from_secs(10);
const DEFAULT_LEVELS: u32 = 2;
/// Functions traced for one answer.
const FUNCTIONS: usize = 16;
/// Callers or callees followed from one point; a popular function has hundreds.
const BRANCHES: usize = 6;
const FIELD_SITES: usize = 12;

pub struct Request<'a> {
    pub path: &'a str,
    pub line: u32,
    pub variable: Option<&'a str>,
    pub direction: Direction,
    /// Steps to callers and callees; 0 stays inside the function.
    pub levels: Option<u32>,
}

#[derive(Debug)]
pub enum TraceError {
    Select(SelectError),
    Flow(FlowError),
    Unreadable { path: String, reason: String },
}

impl std::fmt::Display for TraceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Select(error) => error.fmt(formatter),
            Self::Flow(error) => error.fmt(formatter),
            Self::Unreadable { path, reason } => write!(formatter, "cannot read {path}: {reason}"),
        }
    }
}

#[derive(serde::Serialize)]
pub struct Trace {
    /// The function of the seed first, then the functions the value passes through.
    pub functions: Vec<TracedFunction>,
    /// Where the value goes on, but was not followed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_followed: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub not_followed_omitted: usize,
}

#[derive(serde::Serialize)]
pub struct TracedFunction {
    pub function: String,
    pub at: String,
    /// How the value gets here from an earlier function of the list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reached: Option<String>,
    pub seed: Vec<Box<str>>,
    /// `line role: source <- lines it takes values from; if: lines of its conditions`.
    pub steps: Vec<String>,
    pub lines_in_slice: u32,
    pub lines_total: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub returned: bool,
    /// Backward: parameters the value depends on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<String>,
    /// Backward: where a field in the slice is written. Forward: where a written field is read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub may_exit_early_at: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approximations: Vec<crate::flow::Approximation>,
}

/// Where to slice next, owned so that it outlives the source it came from.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Start {
    Line { line: u32, variable: Option<String> },
    Argument { line: u32, column: u32, index: u16 },
    Return,
    Parameter { index: Option<u16> },
    CallResult { line: u32, column: u32 },
}

struct Visit {
    file: u32,
    function: Option<Range<usize>>,
    start: Start,
    level: u32,
    reached: Option<String>,
}

pub fn trace(
    index: &Index,
    graph: &Graph,
    request: &Request<'_>,
    cancelled: &AtomicBool,
) -> Result<Trace, TraceError> {
    let deadline = Instant::now() + LIMIT;
    let file = file_index(graph, request.path)
        .ok_or_else(|| TraceError::Select(SelectError::UnknownPath { path: request.path.to_owned() }))?;
    let levels = request.levels.unwrap_or(DEFAULT_LEVELS);
    let mut pending = VecDeque::from([Visit {
        file,
        function: None,
        start: Start::Line { line: request.line, variable: request.variable.map(str::to_owned) },
        level: 0,
        reached: None,
    }]);
    let mut seen = HashSet::new();
    let mut trace = Trace { functions: Vec::new(), not_followed: Vec::new(), not_followed_omitted: 0 };
    while let Some(visit) = pending.pop_front() {
        let range = visit.function.as_ref().map(|range| range.start);
        if !seen.insert((visit.file, range, visit.start.clone())) {
            continue;
        }
        let path = &graph.files[visit.file as usize].path;
        if trace.functions.len() >= FUNCTIONS || cancelled.load(Ordering::Relaxed) {
            trace.not_followed.extend(visit.reached.map(|reached| format!("{path}: {reached}")));
            continue;
        }
        let source = std::fs::read_to_string(index.root().join(&**path))
            .map_err(|error| TraceError::Unreadable { path: path.to_string(), reason: error.to_string() })?;
        let found = match slice_at(path, &source, &visit, request.direction, deadline) {
            Ok(found) => found,
            Err(error) if visit.level == 0 => return Err(TraceError::Flow(error)),
            // A later function can be a declaration without a body or a macro.
            Err(error) => {
                let reached = visit.reached.unwrap_or_default();
                let reason = match error {
                    FlowError::NoFunctionAtLine { .. } => "code outside any function".to_owned(),
                    error => error.to_string(),
                };
                trace.not_followed.push(format!("{path}: {reached}: {reason}"));
                continue;
            }
        };
        let function = function_at(graph, visit.file, &found);
        let next = onward(graph, &visit, function, &found, request.direction, &mut trace.not_followed);
        if visit.level < levels {
            pending.extend(next);
        } else {
            trace.not_followed.extend(next.into_iter().filter_map(|next| {
                let path = &graph.files[next.file as usize].path;
                next.reached.map(|reached| format!("{path}: {reached}"))
            }));
        }
        trace.functions.push(describe(graph, &visit, function, found, request.direction));
    }
    trace.not_followed.sort();
    trace.not_followed.dedup();
    trace.not_followed_omitted = cap(&mut trace.not_followed, FUNCTIONS);
    Ok(trace)
}

fn slice_at(path: &str, source: &str, visit: &Visit, direction: Direction, deadline: Instant) -> Result<Slice, FlowError> {
    let language = source_kind(path).ok_or(FlowError::UnsupportedLanguage)?;
    let tree = parse_source(path, source, deadline).ok_or(FlowError::DeadlineExceeded)?;
    let seed = match &visit.start {
        Start::Line { line, variable } => Seed::Line { line: *line, variable: variable.as_deref() },
        Start::Argument { line, column, index } => Seed::Argument { line: *line, column: *column, index: *index },
        Start::Return => Seed::Return,
        Start::Parameter { index } => Seed::Parameter { index: *index },
        Start::CallResult { line, column } => Seed::CallResult { line: *line, column: *column },
    };
    slice(&crate::flow::Request {
        language,
        source,
        root: tree.root_node(),
        function: visit.function.clone(),
        seed,
        direction,
        deadline,
    })
}

/// The callable of the graph that the slice covers.
fn function_at(graph: &Graph, file: u32, slice: &Slice) -> Option<Sym> {
    let file = &graph.files[file as usize];
    graph
        .symbols_of(file)
        .filter(|sym| {
            let symbol = graph.symbol(*sym);
            symbol.kind.is_callable() && symbol.name_line >= slice.start_line && symbol.end_line == slice.end_line
        })
        .min_by_key(|sym| graph.symbol(*sym).name_line)
}

/// Where the value comes from or goes to outside this function.
fn onward(
    graph: &Graph,
    visit: &Visit,
    function: Option<Sym>,
    slice: &Slice,
    direction: Direction,
    not_followed: &mut Vec<String>,
) -> Vec<Visit> {
    let mut next = Vec::new();
    let level = visit.level + 1;
    let path = &graph.files[visit.file as usize].path;
    let name = function.map_or_else(|| slice.function.to_string(), |sym| graph.short_name(sym));
    for call in &slice.calls {
        // A condition matters to whether the statement runs, not to what the value is.
        if call.via_condition {
            continue;
        }
        if direction == Direction::Backward && call.role == CallRole::Argument {
            // `fill(&mut value)`: the callee writes it, and only its body can say what.
            for target in targets(graph, visit.file, call.line, call.column).into_iter().take(BRANCHES) {
                let target = label(graph, target);
                not_followed.push(format!("{path}:{} may write the value through an argument of {target}", call.line));
            }
            continue;
        }
        let start = match (direction, call.role) {
            (Direction::Backward, CallRole::Result) => Start::Return,
            (Direction::Forward, CallRole::Argument) if call.keyword.is_none() => Start::Parameter { index: call.argument },
            _ => continue,
        };
        for target in targets(graph, visit.file, call.line, call.column).into_iter().take(BRANCHES) {
            let symbol = graph.symbol(target);
            let how = match &start {
                Start::Parameter { index: Some(index) } => format!("argument {index} of the call at {path}:{}", call.line),
                Start::Parameter { .. } => format!("receiver of the call at {path}:{}", call.line),
                _ => format!("result used at {path}:{}", call.line),
            };
            next.push(Visit {
                file: graph.file_of[target as usize],
                function: Some(symbol.start_byte as usize..symbol.end_byte as usize),
                start: start.clone(),
                level,
                reached: Some(format!("{} {how}", graph.short_name(target))),
            });
        }
    }
    let Some(function) = function else { return next };
    let callers: Vec<(u32, u32, u32)> = callers(graph, function);
    match direction {
        Direction::Backward => {
            for parameter in slice.parameters.iter().filter(|parameter| !parameter.via_condition) {
                let Some(index) = parameter.index else { continue };
                for &(file, line, column) in callers.iter().take(BRANCHES) {
                    next.push(Visit {
                        file,
                        function: None,
                        start: Start::Argument { line, column, index },
                        level,
                        reached: Some(format!("line {line} passes `{}` to {name}", parameter.name)),
                    });
                }
                note_more_callers(&callers, &name, not_followed);
            }
        }
        Direction::Forward if slice.returned && !slice.returned_via_condition => {
            for &(file, line, column) in callers.iter().take(BRANCHES) {
                next.push(Visit {
                    file,
                    function: None,
                    start: Start::CallResult { line, column },
                    level,
                    reached: Some(format!("line {line} receives the result of {name}")),
                });
            }
            note_more_callers(&callers, &name, not_followed);
        }
        Direction::Forward => {}
    }
    next
}

fn note_more_callers(callers: &[(u32, u32, u32)], name: &str, not_followed: &mut Vec<String>) {
    if callers.len() > BRANCHES {
        not_followed.push(format!("{} more callers of {name}", callers.len() - BRANCHES));
    }
}

/// Callables that the call at this position runs.
fn targets(graph: &Graph, file: u32, line: u32, column: u32) -> Vec<Sym> {
    let facts = &graph.files[file as usize].facts;
    let Some(position) = facts
        .references
        .iter()
        .position(|reference| reference.line == line && reference.column == column)
    else {
        return Vec::new();
    };
    let Some(scope) = facts.references[position].scope else { return Vec::new() };
    let holder = graph.files[file as usize].first_symbol + scope;
    graph
        .outgoing(holder)
        .iter()
        .filter(|edge| edge.reference == position as u32 && edge.confidence == Confidence::Resolved)
        .map(|edge| edge.to)
        .flat_map(|sym| {
            let implementations = graph.implementations(sym);
            if implementations.is_empty() { vec![sym] } else { implementations.to_vec() }
        })
        .filter(|sym| graph.symbol(*sym).kind.is_callable())
        .collect()
}

/// File, line and column of every resolved call, product code first.
fn callers(graph: &Graph, function: Sym) -> Vec<(u32, u32, u32)> {
    let base = graph.implements(function).map_or(&[][..], |base| graph.incoming(base));
    let mut found: Vec<(bool, u32, u32, u32)> = graph
        .incoming(function)
        .iter()
        .chain(base)
        .filter(|edge| edge.confidence == Confidence::Resolved)
        .filter(|edge| graph.reference(**edge).kind == ReferenceKind::Call)
        .map(|edge| {
            let reference = graph.reference(*edge);
            let test = graph.source_of(*edge).is_some_and(|within| graph.is_test(within));
            (test, edge.file, reference.line, reference.column)
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found.into_iter().map(|(_, file, line, column)| (file, line, column)).collect()
}

fn describe(graph: &Graph, visit: &Visit, function: Option<Sym>, slice: Slice, direction: Direction) -> TracedFunction {
    let path = &graph.files[visit.file as usize].path;
    let parameters = slice
        .parameters
        .iter()
        .map(|parameter| if parameter.via_condition { format!("{} (only in a condition)", parameter.name) } else { parameter.name.to_string() })
        .collect();
    TracedFunction {
        function: function.map_or_else(|| slice.function.to_string(), |sym| graph.qualified_name(sym)),
        at: format!("{path}:{}-{}", slice.start_line, slice.end_line),
        reached: visit.reached.clone(),
        steps: slice.steps.iter().map(step_text).collect(),
        lines_in_slice: slice.lines_in_slice,
        lines_total: slice.lines_total,
        returned: slice.returned,
        parameters,
        fields: function.map(|function| fields(graph, function, &slice, direction)).unwrap_or_default(),
        seed: slice.seed,
        may_exit_early_at: slice.error_exits,
        approximations: slice.approximations,
    }
}

fn step_text(step: &Step) -> String {
    let list = |lines: &[u32]| lines.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let role = match step.role {
        crate::flow::Role::Parameter => "parameter",
        crate::flow::Role::Returns => "returns",
        crate::flow::Role::Condition => "condition",
        crate::flow::Role::Defines => "defines",
        crate::flow::Role::Mutates => "mutates",
        crate::flow::Role::Uses => "uses",
    };
    let mut text = format!("{} {role}: {}", step.line, step.text);
    if !step.from.is_empty() {
        text.push_str(&format!(" <- {}", list(&step.from)));
    }
    if !step.guarded_by.is_empty() {
        text.push_str(&format!("; if: {}", list(&step.guarded_by)));
    }
    text
}

/// A value kept in a field leaves the function without any call.
fn fields(graph: &Graph, function: Sym, slice: &Slice, direction: Direction) -> Vec<String> {
    let (here, there) = match direction {
        Direction::Backward => (Access::Read, SiteRole::Write),
        Direction::Forward => (Access::Write, SiteRole::Read),
    };
    let lines: HashSet<u32> = slice.outer.iter().filter(|outer| outer.access == here).map(|outer| outer.line).collect();
    let names: HashSet<&str> = slice
        .outer
        .iter()
        .filter(|outer| outer.access == here)
        .filter_map(|outer| outer.name.rsplit(['.', ':']).next())
        .collect();
    let mut found = Vec::new();
    let mut listed = HashSet::new();
    for edge in graph.outgoing(function) {
        let reference = graph.reference(*edge);
        let member = matches!(
            graph.symbol(edge.to).kind,
            crate::facts::SymbolKind::Field | crate::facts::SymbolKind::Variable | crate::facts::SymbolKind::Constant
        );
        if !member || !lines.contains(&reference.line) || !names.contains(graph.name(edge.to)) || !listed.insert(edge.to) {
            continue;
        }
        let mut places: Vec<String> = sites(graph, edge.to)
            .into_iter()
            .filter(|site| site.role == there && site.within != Some(function))
            .map(|site| {
                let path = &graph.files[site.file as usize].path;
                match site.within {
                    Some(within) => format!("{path}:{} in {}", site.line, graph.short_name(within)),
                    None => format!("{path}:{}", site.line),
                }
            })
            .collect();
        let omitted = cap(&mut places, FIELD_SITES);
        let verb = if there == SiteRole::Write { "written" } else { "read" };
        let places = if places.is_empty() { "nowhere else in the index".to_owned() } else { places.join("; ") };
        let more = if omitted > 0 { format!("; {omitted} more") } else { String::new() };
        found.push(format!("{} {verb} at {places}{more}", label(graph, edge.to)));
    }
    found
}

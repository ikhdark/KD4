//! Answers where a value inside one function comes from and what it affects.

use std::fmt;
use std::ops::Range;
use std::time::Instant;

use codex_tool_artifacts::source::code_sections::SourceKind;
use tree_sitter::Node;

mod aliases;
mod builder;
mod dependence;
mod graph;
mod invocation;
mod javascript;
mod jumps;
mod locate;
mod methods;
mod python;
mod reaching;
mod report;
mod rust;
mod seeds;
mod slice;
mod structures;
mod syntax;
mod targets;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Backward,
    Forward,
}

/// Where a slice starts.
#[derive(Clone, Copy, Debug)]
pub enum Seed<'a> {
    /// Every variable on the line, or only the named one. A dotted path such as
    /// `self.state` names one field.
    Line { line: u32, variable: Option<&'a str> },
    /// Backward: argument `index` of the call whose name starts at (line, column).
    Argument { line: u32, column: u32, index: u16 },
    /// Backward: whatever the function returns, yields or throws.
    Return,
    /// Forward: parameter `index`, not counting a receiver; `None` is the receiver itself.
    Parameter { index: Option<u16> },
    /// Forward: the result of the call whose name starts at (line, column).
    CallResult { line: u32, column: u32 },
}

pub struct Request<'a> {
    pub language: SourceKind,
    pub source: &'a str,
    pub root: Node<'a>,
    /// Byte range of the function; `None` is the innermost callable around the seed line.
    pub function: Option<Range<usize>>,
    pub seed: Seed<'a>,
    pub direction: Direction,
    pub deadline: Instant,
}

#[derive(Debug, serde::Serialize)]
pub struct Slice {
    pub function: Box<str>,
    pub start_line: u32,
    pub end_line: u32,
    /// The variables the slice started from.
    pub seed: Vec<Box<str>>,
    /// In source order, at most one per line.
    pub steps: Vec<Step>,
    /// Backward: the function's parameters that the seed depends on.
    pub parameters: Vec<ReachedParameter>,
    /// Backward: calls whose result or written argument flows into the seed.
    /// Forward: calls that receive the value.
    pub calls: Vec<ReachedCall>,
    /// Forward: the value reaches what the function returns, yields or throws.
    pub returned: bool,
    /// The value only decides which result is returned; it is not part of the result.
    pub returned_via_condition: bool,
    /// Names read or written in the slice that the function does not define.
    pub outer: Vec<OuterName>,
    /// Lines whose `?` can leave the function early: before a backward seed, or with
    /// the value itself in a forward slice. Neither is followed further.
    pub error_exits: Vec<u32>,
    pub lines_total: u32,
    pub lines_in_slice: u32,
    pub approximations: Vec<Approximation>,
}

#[derive(Debug, serde::Serialize)]
pub struct Step {
    pub line: u32,
    pub end_line: u32,
    /// The lines joined into one, at most `STEP_TEXT_BYTES`.
    pub text: Box<str>,
    pub role: Role,
    pub variables: Vec<Box<str>>,
    /// Lines of the steps whose values this one uses.
    pub from: Vec<u32>,
    /// Lines of the conditions that decide whether this runs.
    pub guarded_by: Vec<u32>,
}

pub const STEP_TEXT_BYTES: usize = 200;
/// The start of a longer receiver is enough to recognize it; line and column identify the call.
const QUALIFIER_BYTES: usize = 80;

/// What a step does. A line that does several things has the first that applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Parameter,
    /// Ends this function, or one nested in it, with a value.
    Returns,
    Condition,
    Defines,
    Mutates,
    Uses,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct ReachedParameter {
    /// Not counting a receiver; `None` is the receiver.
    pub index: Option<u16>,
    pub name: Box<str>,
    /// It only decides whether a statement of the slice runs.
    pub via_condition: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallRole {
    /// The call's result flows into the seed.
    Result,
    /// Forward: the argument carries the value.
    /// Backward: the call may write the seed's value through the argument.
    Argument,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct ReachedCall {
    pub line: u32,
    /// One-based, in bytes, of the name's last segment.
    pub column: u32,
    pub role: CallRole,
    /// `None` is the receiver, and always `None` for a result.
    pub argument: Option<u16>,
    /// The name of a keyword argument, whose index is only its written position.
    pub keyword: Option<Box<str>>,
    pub name: Box<str>,
    /// The path or value in front of the name, as written.
    pub qualifier: Option<Box<str>>,
    /// Backward: the result only decides whether a statement of the slice runs.
    /// Forward: the argument depends on the value only through a condition.
    pub via_condition: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Read,
    Write,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub struct OuterName {
    pub line: u32,
    pub name: Box<str>,
    pub access: Access,
}

/// Something the slice assumed instead of proving.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approximation {
    /// A method not known to be read-only was taken to change its receiver.
    MethodMayMutateReceiver,
    /// A method on a binding that is not `mut` was taken to leave it unchanged.
    ImmutableBindingAssumedUnchanged,
    /// A call whose result is used was taken to leave its object arguments unchanged.
    ArgumentsAssumedUnchanged,
    /// A call was taken to change an argument, because it got a mutable reference to it
    /// or, outside Rust, because the call is made only for its effect.
    CallMayMutateArgument,
    /// A change through a second name of the same value was followed by name only.
    AliasesFollowedByName,
    /// A nested function may run at any time; what decides when it runs was not proven.
    NestedFunctionRunsAtAnyTime,
    /// `error_exits` lists `?` operators whose error path was not followed.
    ErrorExitsNotFollowed,
    /// Conditions of earlier early exits are listed without where their values come from.
    EarlyExitConditionsNotExpanded,
    /// Code after an early exit that the value decides is affected but not listed.
    CodeAfterEarlyExitNotListed,
    /// Any call in a `try` body can be the source of the caught error.
    AnyCallInTryMayThrow,
    /// Names in macro arguments were all taken as read.
    MacroArgumentsTakenAsRead,
    /// Code nested too deeply was read only for the names in it.
    DeepNestingReadAsNames,
    /// The parser had to recover from a syntax error in this function.
    SyntaxErrorInFunction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowError {
    NoFunctionAtLine { line: u32 },
    NoFunctionInRange { start_byte: usize, end_byte: usize },
    /// A return value or parameter has no line, so the request must give the range.
    FunctionNotGiven,
    /// `found` lists the variables that are on the line.
    VariableNotOnLine { line: u32, variable: Option<Box<str>>, found: Vec<Box<str>> },
    /// `found` lists the calls on the line as `name:column`.
    NoCallAtPosition { line: u32, column: u32, found: Vec<Box<str>> },
    NoSuchArgument { line: u32, name: Box<str>, index: u16, count: u16 },
    NoSuchParameter { index: Option<u16>, function: Box<str>, count: u16 },
    NoReturnValue { function: Box<str> },
    SeedNeedsDirection { direction: Direction },
    UnsupportedLanguage,
    FunctionTooLarge { lines: u32 },
    DeadlineExceeded,
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFunctionAtLine { line } => {
                write!(f, "Line {line} is not inside a function. Give a line from a function's body.")
            }
            Self::NoFunctionInRange { start_byte, end_byte } => {
                write!(f, "Bytes {start_byte}..{end_byte} hold no function with a body.")
            }
            Self::FunctionNotGiven => f.write_str("Name the function whose return value or parameter to trace."),
            Self::VariableNotOnLine { line, variable, found } => {
                match variable {
                    Some(variable) => write!(f, "`{variable}` is not a variable on line {line}.")?,
                    None => write!(f, "Line {line} has no variable.")?,
                }
                if found.is_empty() {
                    f.write_str(" Give a line that reads or assigns the variable.")
                } else {
                    write!(f, " Variables there: {}.", found.join(", "))
                }
            }
            Self::NoCallAtPosition { line, column, found } => {
                write!(f, "No call name starts at line {line}, column {column}.")?;
                if found.is_empty() {
                    f.write_str(" The line has no call.")
                } else {
                    write!(f, " Calls there, as name:column: {}.", found.join(", "))
                }
            }
            Self::NoSuchArgument { line, name, index, count } => {
                write!(f, "The call to `{name}` on line {line} has no argument with index {index}; it has {count}, counted from 0.")
            }
            Self::NoSuchParameter { index: Some(index), function, count } => {
                write!(f, "`{function}` has no parameter with index {index}; it has {count}, counted from 0 without a receiver.")
            }
            Self::NoSuchParameter { index: None, function, .. } => {
                write!(f, "`{function}` has no receiver.")
            }
            Self::NoReturnValue { function } => write!(f, "`{function}` returns no value."),
            Self::SeedNeedsDirection { direction: Direction::Backward } => {
                f.write_str("Arguments and return values can only be traced backward.")
            }
            Self::SeedNeedsDirection { direction: Direction::Forward } => {
                f.write_str("Parameters and call results can only be traced forward.")
            }
            Self::UnsupportedLanguage => {
                f.write_str("Value tracing supports Rust, JavaScript, TypeScript and Python. Read the function instead.")
            }
            Self::FunctionTooLarge { lines } => {
                write!(f, "The function is too large to trace ({lines} lines). Trace from a smaller function inside it, or read the lines around the value.")
            }
            Self::DeadlineExceeded => f.write_str("Tracing ran out of time. Retry, or trace a smaller function."),
        }
    }
}

impl std::error::Error for FlowError {}

/// The statements of one function that the seed depends on, or that depend on it.
pub fn slice(request: &Request<'_>) -> Result<Slice, FlowError> {
    if request.language == SourceKind::PowerShell {
        return Err(FlowError::UnsupportedLanguage);
    }
    let needed = match request.seed {
        Seed::Line { .. } => request.direction,
        Seed::Argument { .. } | Seed::Return => Direction::Backward,
        Seed::Parameter { .. } | Seed::CallResult { .. } => Direction::Forward,
    };
    if needed != request.direction {
        return Err(FlowError::SeedNeedsDirection { direction: needed });
    }
    let function = locate::function(request)?;
    let graph = builder::build(request, &function)?;
    let mut flow = slice::Flow::new(&graph, request.deadline);
    let seeds = seeds::find(request, &function, &mut flow)?;
    let reached = flow.close(&seeds, request.direction)?;
    Ok(report::assemble(request, &function, &mut flow, &seeds, &reached))
}

//! Reads errors that a compiler, linker or linter prints on one line, and Cargo's JSON messages.

use std::sync::LazyLock;

use regex_lite::Captures;
use regex_lite::Regex;
use serde::Deserialize;

use super::FailureClass;
use super::Problem;
use super::environment::message_class;
use crate::shell_output_summary::git_whitespace_error;

/// What one line reports.
pub(super) struct Reported {
    pub(super) problem: Problem,
    pub(super) kind: Kind,
    /// The project, crate or target that did not build, if the line names it.
    pub(super) unit: Option<String>,
}

pub(super) enum Kind {
    Error,
    Lint,
    /// The environment or a tool, not the source, is at fault.
    Class(FailureClass),
    /// It only counts or repeats others.
    Summary,
}

/// Crates that are missing, or that another compiler built.
const TOOLCHAIN_CODES: [&str; 7] = [
    "E0460", "E0461", "E0462", "E0463", "E0514", "E0554", "E0786",
];
const EXHAUSTED_CODES: [&str; 4] = ["C1002", "C1060", "C1076", "LNK1102"];
const LOCKED_OUTPUT_CODES: [&str; 3] = ["C1033", "C1041", "CS2012"];
/// Short messages of rustc have no note that tells a denied lint from an error.
const LINT_MESSAGES: [&str; 5] = [
    "unused ",
    "use of deprecated ",
    "unreachable ",
    "unneeded ",
    "this lint expectation ",
];

fn reads_as_lint(message: &str) -> bool {
    LINT_MESSAGES.iter().any(|start| message.starts_with(start))
        || message.contains(" is never ")
        || message.contains(" are never ")
}

/// What an error with a place or a code comes down to.
pub(super) fn kind_of(code: Option<&str>, message: &str) -> Kind {
    if let Some(class) = message_class(message)
        && matches!(
            class,
            FailureClass::OutOfResources | FailureClass::FileInUse
        )
    {
        return Kind::Class(class);
    }
    match code {
        Some(code) if TOOLCHAIN_CODES.contains(&code) => {
            Kind::Class(FailureClass::ToolchainMismatch)
        }
        Some(code) if EXHAUSTED_CODES.contains(&code) => Kind::Class(FailureClass::OutOfResources),
        Some(code) if LOCKED_OUTPUT_CODES.contains(&code) => Kind::Class(FailureClass::FileInUse),
        None if reads_as_lint(message) => Kind::Lint,
        _ => Kind::Error,
    }
}

pub(super) fn reported(line: &str) -> Option<Reported> {
    let is_error = line.contains("error");
    if is_error && let Some(found) = linker_error(line) {
        return Some(found);
    }
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    if is_error {
        return compiler_error(line);
    }
    python_lint(line)
}

fn compiler_error(line: &str) -> Option<Reported> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            // rustc in short form, clang, GCC and tsc in pretty form
            r"^(?P<path>.+?):(?P<line>\d+)(?::\d+)?:? (?:- )?(?:fatal )?error(?:\[(?P<rustc>\w+)\])?",
            r"(?: (?P<code>[A-Z]+\d+))?: (?P<message>.*)$",
            // tsc, MSVC and MSBuild
            r"|^(?P<path2>.+?)\((?P<line2>\d+)(?:,\d+)*\)\s*: (?:fatal )?error (?P<code2>[A-Z]+\d+)\s*: (?P<message2>.*)$",
            r"|^(?:[\w.]+ : )?(?:fatal )?error (?P<code3>[A-Z]+\d+)\s*: (?P<message3>.*)$",
        ))
        .expect("valid compiler error regex")
    });
    let found = ERROR.captures(line)?;
    let text = |names: &[&str]| names.iter().find_map(|name| group(&found, name));
    let path = text(&["path", "path2"]);
    if path.is_some_and(|path| !is_path(path)) {
        return None;
    }
    let code = text(&["rustc", "code", "code2", "code3"]);
    let (message, unit) = without_project(text(&["message", "message2", "message3"])?);
    Some(Reported {
        kind: kind_of(code, message),
        problem: Problem {
            code: code.map(str::to_string),
            message: message.to_string(),
            path: path.map(str::to_string),
            line: text(&["line", "line2"]).and_then(|line| line.parse().ok()),
        },
        unit: unit.map(str::to_string),
    })
}

/// MSBuild ends a line with its project: `message [C:\x\app.csproj]`.
fn without_project(message: &str) -> (&str, Option<&str>) {
    message
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once(" ["))
        .filter(|(_, project)| project.ends_with("proj"))
        .map_or((message, None), |(message, project)| {
            (message, Some(project))
        })
}

/// Not a path with the place of another line before it, as a search prints, nor prose.
fn is_path(text: &str) -> bool {
    !text.contains(['"', '\'', '`', '|', '{'])
        && !text
            .split(':')
            .skip(1)
            .any(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub(super) fn linker_error(line: &str) -> Option<Reported> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static MSVC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[\s:])(?:fatal )?error (LNK\d+)\s*: (.*)$").expect("valid linker regex")
    });
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static LLD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[\s\\/])(?:rust-lld|lld-link|ld\.lld|lld)(?:\.exe)?: error: (.*)$")
            .expect("valid lld regex")
    });
    if line.contains("LNK")
        && let Some(found) = MSVC.captures(line)
    {
        let (message, _) = without_project(found[2].trim());
        let path = quoted_path(message);
        let kind = match &found[1] {
            "LNK1120" => Kind::Summary,
            "LNK1104" if path.is_some_and(is_linker_output) => Kind::Class(FailureClass::FileInUse),
            "LNK1168" => Kind::Class(FailureClass::FileInUse),
            "LNK1104" | "LNK1181" => Kind::Class(FailureClass::MissingPath),
            "LNK1180" => Kind::Class(FailureClass::OutOfResources),
            code if EXHAUSTED_CODES.contains(&code) => Kind::Class(FailureClass::OutOfResources),
            _ => Kind::Class(FailureClass::LinkError),
        };
        return Some(Reported {
            problem: Problem {
                code: Some(found[1].to_string()),
                message: message.to_string(),
                path: path.map(str::to_string),
                line: None,
            },
            kind,
            unit: None,
        });
    }
    if line.contains("lld") {
        let message = LLD.captures(line)?.get(1)?.as_str().trim();
        let writes = message.contains("failed to open") || message.contains("failed to write");
        let class = match message_class(message) {
            Some(FailureClass::AccessDenied) if writes => FailureClass::FileInUse,
            Some(class) => class,
            // The reason can be cut off where a terminal wraps the line.
            None if message.starts_with("could not open '") => FailureClass::MissingPath,
            None => FailureClass::LinkError,
        };
        return Some(Reported {
            problem: Problem {
                path: quoted_path(message).map(str::to_string),
                ..Problem::of(message)
            },
            kind: Kind::Class(class),
            unit: None,
        });
    }
    None
}

fn is_linker_output(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    [".exe", ".dll", ".pdb", ".ilk", ".node"]
        .iter()
        .any(|kind| path.ends_with(kind))
}

/// Ruff and flake8: `path:1:2: F401 message`.
fn python_lint(line: &str) -> Option<Reported> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static LINT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(.+?\.pyi?):(\d+):\d+: ([A-Z]+\d+) (.*)$").expect("valid Python lint regex")
    });
    if !line.contains(".py") {
        return None;
    }
    let found = LINT.captures(line)?;
    is_path(&found[1]).then(|| Reported {
        problem: Problem {
            code: Some(found[3].to_string()),
            message: found[4].to_string(),
            path: Some(found[1].to_string()),
            line: found[2].parse().ok(),
        },
        kind: Kind::Lint,
        unit: None,
    })
}

/// ESLint prints `3:5  error  message  rule` below the path of the file.
pub(super) fn eslint_finding(line: &str, path: &str) -> Option<Problem> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static FINDING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s+(\d+):\d+\s+error\s+(.+?)(?:\s{2,}(\S+))?$").expect("valid ESLint regex")
    });
    if !line.contains(" error ") {
        return None;
    }
    let found = FINDING.captures(line)?;
    Some(Problem {
        code: group_at(&found, 3).map(str::to_string),
        message: found[2].to_string(),
        path: Some(path.to_string()),
        line: found[1].parse().ok(),
    })
}

/// rustfmt prints `Diff in path:3:`, and `git diff --check` `path:3: trailing whitespace.`
pub(super) fn format_finding(line: &str) -> Option<Problem> {
    let (place, message) = match line.strip_prefix("Diff in ") {
        Some(place) if line.ends_with(':') => (place, "Diff"),
        _ if git_whitespace_error(line) => line.rsplit_once(": ")?,
        _ => return None,
    };
    let (path, line) = path_and_line(place)?;
    Some(Problem {
        path: Some(path.to_string()),
        line: Some(line),
        ..Problem::of(message)
    })
}

/// A path as printed, and a line.
pub(super) type Place<'a> = (&'a str, u32);

/// `path:3:5`, `path:3:5:` and `path:3`.
pub(super) fn path_and_line(text: &str) -> Option<Place<'_>> {
    let (rest, last) = text.trim_end_matches(':').rsplit_once(':')?;
    let last = last.parse().ok()?;
    match rest.rsplit_once(':') {
        Some((path, line)) => match line.parse() {
            Ok(line) => Some((path, line)),
            Err(_) => Some((rest, last)),
        },
        None => Some((rest, last)),
    }
}

/// The first quoted text that looks like a path.
pub(super) fn quoted_path(message: &str) -> Option<&str> {
    let mut rest = message;
    while let Some(start) = rest.find(['\'', '"', '`']) {
        let quote = &rest[start..=start];
        let text = &rest[start + 1..];
        let end = text.find(quote)?;
        let quoted = &text[..end];
        if quoted.contains(['/', '\\', '.']) && !quoted.contains(['\n', '<']) {
            return Some(quoted);
        }
        rest = &text[end + 1..];
    }
    None
}

fn group<'a>(found: &Captures<'a>, name: &str) -> Option<&'a str> {
    found.name(name).map(|text| text.as_str())
}

fn group_at<'a>(found: &Captures<'a>, index: usize) -> Option<&'a str> {
    found.get(index).map(|text| text.as_str())
}

pub(super) fn is_json_message(line: &str) -> bool {
    line.starts_with(r#"{"reason":"compiler-message""#)
        || line.starts_with(r#"{"$message_type":"diagnostic""#)
}

/// A message of `cargo --message-format=json`, or of rustc itself.
pub(super) fn json_error(line: &str) -> Option<Reported> {
    #[derive(Deserialize)]
    struct CargoMessage {
        message: Diagnostic,
        target: Target,
    }
    #[derive(Deserialize)]
    struct Target {
        name: String,
    }
    #[derive(Deserialize)]
    struct Diagnostic {
        level: String,
        message: String,
        code: Option<Code>,
        #[serde(default)]
        spans: Vec<Span>,
    }
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    #[derive(Deserialize)]
    struct Span {
        file_name: String,
        line_start: u32,
        is_primary: bool,
    }
    let (diagnostic, unit) = match serde_json::from_str::<CargoMessage>(line) {
        Ok(cargo) => (cargo.message, Some(cargo.target.name)),
        Err(_) => (serde_json::from_str::<Diagnostic>(line).ok()?, None),
    };
    if !diagnostic.level.starts_with("error") {
        return None;
    }
    let code = diagnostic.code.map(|code| code.code);
    let is_numbered = |code: &str| code.starts_with('E') && code.len() == 5;
    let place = diagnostic.spans.into_iter().find(|span| span.is_primary);
    let kind = if diagnostic.message.starts_with("aborting due to") {
        Kind::Summary
    } else if code.as_deref().is_some_and(|code| !is_numbered(code)) {
        Kind::Lint
    } else {
        kind_of(code.as_deref(), &diagnostic.message)
    };
    Some(Reported {
        problem: Problem {
            code,
            message: diagnostic.message,
            line: place.as_ref().map(|span| span.line_start),
            path: place.map(|span| span.file_name),
        },
        kind,
        unit,
    })
}

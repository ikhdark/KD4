//! Reads an `error: ...` block of rustc, Cargo, Git and others with the notes and causes below it.

use super::EXIT_CODE;
use super::Reader;
use super::names_path;
use super::names_stale_lockfile;
use crate::failure::FailureClass;
use crate::failure::Problem;
use crate::failure::environment::message_class;
use crate::failure::located;
use crate::failure::located::Kind;

/// What says that an earlier error stopped the run. It is no problem of its own.
const CONSEQUENCES: [&str; 8] = [
    "could not compile `",
    "aborting due to ",
    "process didn't exit successfully",
    "test failed, to rerun",
    "doctest failed, to rerun",
    "build failed",
    "recipe `",
    "command failed",
];

/// Cargo cannot use a manifest, which is part of the source.
const MANIFEST_ERRORS: [&str; 5] = [
    "failed to parse manifest",
    "failed to load manifest",
    "failed to select a version",
    "failed to parse lock file",
    "invalid manifest",
];

/// What marks the notes of a denied lint.
const LINT_NOTES: [&str; 5] = [
    "`-D ",
    "`-F ",
    "`#[deny(",
    "`#[forbid(",
    "the lint level is defined here",
];
const CLIPPY_PAGES: &str = "rust-clippy/";

/// What is known from the lines below the header.
#[derive(Default)]
struct Body<'a> {
    place: Option<(&'a str, u32)>,
    /// The first reason of the environment, or the exhausted machine behind it.
    reason: Option<(FailureClass, &'a str)>,
    lint: bool,
    lint_name: Option<String>,
}

impl<'a> Reader<'a> {
    pub(super) fn diagnostic(&mut self, index: usize, line: &'a str) -> Option<usize> {
        let (code, message) = header(line)?;
        let (body, next) = self.body(index + 1, message);
        let mut problem = Problem {
            code: code.map(str::to_string),
            path: body.place.map(|(path, _)| path.to_string()),
            line: body.place.map(|(_, line)| line),
            ..Problem::of(message)
        };
        let is_consequence = CONSEQUENCES.iter().any(|start| message.starts_with(start));
        let unit = message
            .strip_prefix("could not compile `")
            .or_else(|| message.strip_prefix("failed to run custom build command for `"))
            .and_then(|rest| rest.split(['`', ' ']).next());
        if let Some(unit) = unit {
            self.findings.add_failed_unit(unit);
        }
        if message.starts_with("aborting due to ") {
            self.findings.compiler_stopped();
        }
        let exhausted = body
            .reason
            .filter(|(class, _)| *class == FailureClass::OutOfResources);
        let is_source = code.is_some() || body.place.is_some();
        if names_stale_lockfile(message) {
            problem.path = None;
            self.findings.add(FailureClass::StaleLockfile, problem);
        } else if let Some((class, reason)) = exhausted.or(body.reason.filter(|_| !is_source)) {
            if problem.path.is_none() && names_path(class) {
                problem.path = located::quoted_path(message).map(str::to_string);
            }
            if is_consequence {
                problem.message = reason.to_string();
            } else if reason != message {
                problem.message = format!("{message}: {reason}");
            }
            self.findings.add(class, problem);
        } else if is_source {
            match located::kind_of(code, message) {
                Kind::Class(class) => self.findings.add(class, problem),
                _ if body.lint => {
                    problem.code = body.lint_name;
                    self.findings.add_lint(problem);
                }
                Kind::Lint => self.findings.add_lint(problem),
                Kind::Error | Kind::Summary => self.findings.add_error(problem),
            }
        } else if message.starts_with("linking with `") {
            self.linking = Some(problem);
        } else if MANIFEST_ERRORS
            .iter()
            .any(|start| message.starts_with(start))
        {
            self.findings.add_error(problem);
        } else if !is_consequence {
            self.findings.add(FailureClass::Unknown, problem);
        }
        Some(next)
    }

    fn body(&mut self, mut index: usize, message: &'a str) -> (Body<'a>, usize) {
        let mut body = Body {
            reason: message_class(message).map(|class| (class, message)),
            ..Body::default()
        };
        // What a cause says can need the line before it: which process was not started, and why.
        let mut said = message;
        while let Some(&line) = self.lines.get(index) {
            let trimmed = line.trim_start();
            if !belongs_below(line, trimmed) {
                break;
            }
            index += 1;
            if trimmed.is_empty()
                || trimmed == "Caused by:"
                || trimmed.starts_with("help:") && !is_lint_note(trimmed)
            {
                continue;
            }
            if let Some(place) = trimmed.strip_prefix("--> ") {
                body.place = body.place.or_else(|| located::path_and_line(place));
                continue;
            }
            if is_snippet(trimmed) {
                continue;
            }
            body.lint |= is_lint_note(trimmed);
            if body.lint_name.is_none()
                && let Some((_, name)) = trimmed
                    .split_once(CLIPPY_PAGES)
                    .and_then(|(_, page)| page.split_once('#'))
            {
                body.lint_name = Some(format!("clippy::{name}"));
            }
            let text = trimmed.strip_prefix("= note: ").unwrap_or(trimmed);
            if let Some(found) = located::linker_error(text) {
                self.report(found);
                continue;
            }
            let is_settled = body
                .reason
                .is_some_and(|(class, _)| class == FailureClass::OutOfResources);
            if !is_settled
                && let Some(class) = message_class(&format!("{said} {text}"))
                && (body.reason.is_none() || class == FailureClass::OutOfResources)
            {
                body.reason = Some((class, text));
            }
            said = text;
        }
        (body, index)
    }
}

/// `error[E0308]: message`, `error: message` and `fatal: message`.
fn header(line: &str) -> Option<(Option<&str>, &str)> {
    let rest = ["error", "fatal", "ERROR"]
        .iter()
        .find_map(|label| line.strip_prefix(label))?;
    let (code, rest) = match rest.strip_prefix('[') {
        Some(rest) => {
            let (code, rest) = rest.split_once(']')?;
            (Some(code), rest)
        }
        None => (None, rest),
    };
    let message = rest.strip_prefix(": ")?.trim();
    (!message.is_empty()).then_some((code, message))
}

/// Notes, causes and quoted source are indented or have a label of their own.
fn belongs_below(line: &str, trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.len() < line.len() && !trimmed.starts_with("thread '")
        || ["Caused by:", "note: ", "help: ", "...", EXIT_CODE]
            .iter()
            .any(|start| line.starts_with(start))
        // Cargo says where it looked for a package.
        || ["location searched: ", "required by ", "As a reminder, "]
            .iter()
            .any(|start| line.starts_with(start))
        || is_snippet(line)
}

/// `12 | source` and the marks below it.
fn is_snippet(trimmed: &str) -> bool {
    trimmed
        .trim_start_matches(|first: char| first.is_ascii_digit())
        .trim_start()
        .starts_with('|')
}

fn is_lint_note(trimmed: &str) -> bool {
    trimmed.contains(CLIPPY_PAGES) || LINT_NOTES.iter().any(|note| trimmed.contains(note))
}

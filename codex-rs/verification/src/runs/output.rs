//! Owns what the text that a command printed says about its programs.

use std::collections::BTreeSet;

use super::visit::hosts;

/// What the runtimes print when a program ends by a crash.
const CRASHES: &[&str] = &[
    "\nNode.js v", "Traceback (most recent call last)", "\nSyntaxError: ", "\nIndentationError: ", "' panicked at ",
    "Unhandled exception", "Exception in thread", "PHP Fatal error", "Segmentation fault", "goroutine 1 [running]",
];
/// What Go, .NET and their kind print when there is no program to start.
const BUILD_FAILURES: &[&str] = &["The build failed. Fix the build errors", "\n# command-line-arguments", "BUILD FAILED", "BUILD FAILURE"];
/// What PowerShell prints where a script of its own went wrong.
const SHELL_ERRORS: &[&str] = &["ParserError:", "\nLine |\n", "is not recognized as a name of a cmdlet"];
/// What a program prints whose reader has seen enough, as behind `Select-Object -First 3`.
const CUT: &[&str] = &["failed printing to stdout", "BrokenPipeError", "OSError: [Errno 22] Invalid argument"];
/// What servers say when they are ready.
const SERVES: &[&str] = &["listening", "http://localhost", "http://127.0.0.1", "http://0.0.0.0", "http://[::", "serving "];
/// What servers answer when they have no page or when their code failed.
const ERROR_PAGES: &[&str] = &[
    "Internal Server Error", "404 Not Found", "404: This page could not be found", "Cannot GET /", "Cannot POST /",
    "{\"detail\":\"Not Found\"}", "Error code: 404", "502 Bad Gateway", "__next_error__",
];
/// The lines of a build tool, up to the start of the program.
const BUILD_LINES: &[&str] = &["Running `", "Finished `", "Compiling ", "Blocking waiting for file lock"];

/// What the texts so far have shown.
#[derive(Clone, Debug, Default)]
pub(super) struct Printed {
    pub(super) has_crashed: bool,
    pub(super) has_no_program: bool,
    pub(super) has_shell_error: bool,
    pub(super) is_cut: bool,
    /// It says that it waits for requests.
    pub(super) serves: bool,
    /// It holds more than what the tools that start a program say themselves.
    pub(super) is_something: bool,
    /// Other machines that it names.
    pub(super) hosts: BTreeSet<String>,
}

impl Printed {
    /// `echoed` are the command lines that a task runner repeats before it starts them.
    pub(super) fn add(&mut self, text: &str, echoed: &[String]) {
        let text = &plain(text);
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        if !text.trim().is_empty() {
            self.has_crashed = has(CRASHES);
        }
        self.has_no_program |= has(BUILD_FAILURES);
        self.has_shell_error |= has(SHELL_ERRORS);
        self.is_cut |= has(CUT);
        self.hosts.extend(hosts(text));
        let own = own(text, echoed).to_ascii_lowercase();
        self.serves |= SERVES.iter().any(|word| own.contains(word));
        self.is_something |= !own.trim().is_empty();
    }
}

/// Without what the tools say that build and start the program.
fn own(text: &str, echoed: &[String]) -> String {
    let lines = text.lines().map(str::trim).collect::<Vec<_>>();
    let is_built = |line: &&str| BUILD_LINES.iter().any(|start| line.starts_with(start));
    let start = lines.iter().rposition(is_built).map_or(0, |last| last + 1);
    let is_echo = |line: &str| line.starts_with("> ") || echoed.iter().any(|echoed| line == echoed);
    lines[start..].iter().filter(|line| !is_echo(line)).copied().collect::<Vec<_>>().join("\n")
}

/// Whether a request got an answer that says that the server could not serve it. Where the text shows
/// several answers, one good one is enough.
pub(super) fn is_refused(text: &str) -> bool {
    let text = plain(text);
    let mut statuses = text.lines().filter_map(status).peekable();
    if statuses.peek().is_some() {
        return statuses.all(|status| status >= 400);
    }
    ERROR_PAGES.iter().any(|page| text.contains(page))
}

/// `HTTP/1.1 500 Internal Server Error`, `StatusCode : 500` or only `500`.
fn status(line: &str) -> Option<u16> {
    let line = line.trim();
    let number = match line.strip_prefix("HTTP/") {
        Some(rest) => rest.split_whitespace().nth(1)?,
        None => line.strip_prefix("StatusCode").map_or(line, |rest| rest.trim_start_matches([' ', ':'])),
    };
    (number.len() == 3).then(|| number.parse().ok()).flatten().filter(|status| (100..600).contains(status))
}

/// Without the sequences that move the cursor, choose colors or set the title of a terminal.
fn plain(text: &str) -> String {
    const ESCAPE: char = '\u{1b}';
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        if char != ESCAPE {
            plain.push(char);
            continue;
        }
        match chars.next() {
            Some('[') => { let _ = chars.by_ref().find(|char| ('@'..='~').contains(char)); },
            // Its end is a bell, or an escape with a backslash.
            Some(']') => {
                if chars.by_ref().find(|char| matches!(char, '\u{7}' | '\u{1b}')) == Some(ESCAPE) {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    plain
}

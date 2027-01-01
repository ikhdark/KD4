//! Owns what the text that a command printed says about its programs.

use std::collections::BTreeSet;

use super::visit::Target;
use super::visit::Visit;
use super::visit::Visitor;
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

/// Whether a request got an answer that says that the server could not serve it. Its client
/// has already ended well. The text is that of the whole command: a refusal that no line ties to
/// this endpoint leaves a batch undecided, as do answers about it that contradict each other.
pub(super) fn refused(text: &str, target: &Target, single: bool) -> Option<bool> {
    let text = plain(text);
    let has_error = |line: &str| {
        ERROR_PAGES.iter().any(|page| line.contains(page))
            || line.contains("ERR_CONNECTION_REFUSED") || line.contains("ECONNREFUSED")
    };
    if single {
        // A redirect or a login challenge comes before the answer that counts.
        if let Some(code) = text.lines().filter_map(header).last() {
            return Some(code >= 400);
        }
        let stated = text.lines().filter_map(|line| attribute(line).or_else(|| number(line))).collect::<Vec<_>>();
        let beside = text.lines().filter_map(beside_address);
        let codes = stated.iter().copied().chain(beside).map(|code| code >= 400).collect::<Vec<_>>();
        return Some(match agreed(&codes) {
            // A number beside an address need not be a status. Words that name an error are plainer.
            Some(false) if stated.is_empty() => text.lines().any(has_error),
            Some(is_refused) => is_refused,
            None if codes.is_empty() => text.lines().any(has_error),
            // One client can ask several routes and name only the server. Not all of them answered.
            None => true,
        });
    }
    let about_target = |line: &&str| {
        let targets = Visit::read(Visitor::Client, line, std::path::Path::new("")).targets;
        targets.len() == 1 && targets.contains(target)
    };
    let answers = text.lines().filter(about_target).filter_map(|line| {
        if has_error(line) { Some(true) } else { beside_address(line).map(|code| code >= 400) }
    }).collect::<Vec<_>>();
    if !answers.is_empty() {
        return agreed(&answers);
    }
    let is_refusal = |line: &str| {
        let code = header(line).or_else(|| attribute(line)).or_else(|| beside_address(line)).or_else(|| number(line));
        code.is_some_and(|code| code >= 400) || has_error(line)
    };
    (!text.lines().any(is_refusal)).then_some(false)
}

fn agreed(answers: &[bool]) -> Option<bool> {
    let first = *answers.first()?;
    answers.iter().all(|answer| *answer == first).then_some(first)
}

/// `HTTP/1.1 500 Internal Server Error`
fn header(line: &str) -> Option<u16> {
    number(line.trim().strip_prefix("HTTP/")?.split_whitespace().nth(1)?)
}

/// `StatusCode : 500`
fn attribute(line: &str) -> Option<u16> {
    let rest = ["StatusCode", "status:", "status="].iter().find_map(|name| line.trim().strip_prefix(name))?;
    number(rest.trim_start_matches([' ', ':']).split_whitespace().next()?)
}

/// `GET http://localhost:3000/ 500`, `500 http://localhost:3000/`, `http://localhost:3000/ -> status=500`,
/// but not `http://localhost:3000/ loaded in 512 ms`.
fn beside_address(line: &str) -> Option<u16> {
    let words = line.split_whitespace().collect::<Vec<_>>();
    let at = words.iter().position(|word| word.contains("://"))?;
    let code = |word: &&str| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        attribute(word).or_else(|| number(word))
    };
    let after = words[at + 1..].iter().find(|word| word.contains(|c: char| c.is_ascii_alphanumeric()));
    after.and_then(code).or_else(|| at.checked_sub(1).and_then(|before| code(&words[before])))
}

fn number(word: &str) -> Option<u16> {
    let word = word.trim();
    (word.len() == 3).then(|| word.parse().ok()).flatten().filter(|status| (100..600).contains(status))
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

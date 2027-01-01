//! Owns which source locations the errors of a failed build, check or test name.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex_lite::Regex;

const MAX_LOCATIONS: usize = 64;
/// A longer line is data, not a diagnostic.
const MAX_LINE_BYTES: usize = 4096;

/// A place that an error names, with the path as the program printed it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ErrorLocation {
    pub path: String,
    /// None for an outdated lock file, which is wrong as a whole.
    pub line: Option<u32>,
}

/// What tells that a line with a location is about an error.
#[derive(Clone, Copy)]
enum Evidence {
    /// The label above it, which can also be that of a warning.
    Block,
    /// Its form: a program prints it only where it failed.
    Frame,
    /// A word in the line itself. Without one it can be a search hit or other data.
    Label,
}

#[expect(clippy::expect_used, reason = "the patterns are fixed source literals, not runtime input")]
static LOCATIONS: LazyLock<[(Evidence, Regex); 7]> = LazyLock::new(|| {
    [
        // rustc, and Cargo for a manifest.
        (Evidence::Block, r"^(?:-->|:::) (.+?):(\d+):\d+$"),
        (Evidence::Frame, r#"^File "([^"]+)", line (\d+)"#),
        (Evidence::Frame, r"^thread '.*' (?:\(\d+\) )?panicked at (.+?):(\d+):\d+:?$"),
        // A JavaScript frame, or the position that PowerShell prints.
        (Evidence::Frame, r"^(?:at|At) (?:.*\()?(?:file:///)?((?:[A-Za-z]:)?[^():]+):(\d+)(?::\d+\)?$| char:)"),
        (Evidence::Frame, r"^[\w.-]+: ((?:[A-Za-z]:)?[^:]+\.ps1):(\d+)$"),
        (Evidence::Frame, r"^error: (?:cannot update )?the lock file (.+?) (?:because|needs to be updated)"),
        // path:line, path:line:column and path(line,column).
        (Evidence::Label, r#"^(?:file:///)?((?:[A-Za-z]:[\\/])?[^\s:"'`()<>|*?,]+\.[A-Za-z][A-Za-z0-9]{0,5})(?::|\()(\d+)"#),
    ]
    .map(|(evidence, pattern)| (evidence, Regex::new(pattern).expect("valid location pattern")))
});

#[derive(Clone, Copy, PartialEq)]
enum Severity {
    Error,
    Warning,
}

/// What a line says about itself and the lines below it, such as a location or a note.
fn severity(line: &str) -> Option<Severity> {
    let labelled = |label: &str| {
        let ends = |rest: &str| rest.starts_with([':', '[', ' ', '(']);
        line.strip_prefix(label).is_some_and(ends)
            || line.split_once(label).is_some_and(|(before, rest)| before.ends_with(": ") && ends(rest))
    };
    if labelled("error") || labelled("Error") {
        Some(Severity::Error)
    } else if labelled("warning") || labelled("Warning") {
        Some(Severity::Warning)
    } else {
        None
    }
}

/// The locations that the errors name, in order of appearance. A failed run also prints warnings,
/// and those often name files that have nothing to do with the failure, so they do not count.
/// `output` has no terminal escape sequences.
pub fn error_locations(output: &str) -> Vec<ErrorLocation> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut block = Severity::Error;
    for line in output.lines().filter(|line| line.len() <= MAX_LINE_BYTES).map(str::trim) {
        // A blank line ends a diagnostic.
        block = if line.is_empty() { Severity::Error } else { severity(line).unwrap_or(block) };
        let Some((evidence, captures)) = LOCATIONS.iter()
            .find_map(|(evidence, pattern)| Some((evidence, pattern.captures(line)?)))
        else {
            continue;
        };
        let is_error = match evidence {
            Evidence::Frame => true,
            Evidence::Block => block == Severity::Error,
            Evidence::Label => block == Severity::Error && line.to_ascii_lowercase().contains("error"),
        };
        let (true, Some(path)) = (is_error, captures.get(1)) else { continue };
        let line = captures.get(2).and_then(|line| line.as_str().parse().ok());
        let location = ErrorLocation { path: path.as_str().to_owned(), line };
        if seen.insert(location.clone()) {
            found.push(location);
            if found.len() == MAX_LOCATIONS {
                break;
            }
        }
    }
    found
}

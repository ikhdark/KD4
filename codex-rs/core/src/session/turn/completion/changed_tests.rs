//! Owns detecting that a turn edited tests which already existed.

use std::path::Path;
use std::time::Instant;

use codex_tool_artifacts::source::code_sections::existing_tests_changed;
use tokio_util::sync::CancellationToken;

use crate::bounded_path_list::bounded_path_list;

const TESTS_CHANGED: &str = "Existing tests were changed or deleted in:";
const TEST_FILES_CHANGED: &str = "Files that look like tests were changed or deleted:";
const TESTS_NOT_COMPARED: &str = "Not checked for changed tests:";

/// Test files by common convention: a test directory or a test-named file.
/// This only selects paths for the advisory below; it discovers no tests.
fn conventional_test_path(path: &str, include_spec_dirs: bool) -> bool {
    const TEST_DIRECTORIES: [&str; 3] = ["test", "tests", "__tests__"];
    const TEST_SUFFIXES: [&str; 6] = [
        "_test.py",
        "_tests.py",
        "_test.go",
        "_test.rs",
        "_tests.rs",
        "_spec.rb",
    ];
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    let mut components = normalized.split('/').collect::<Vec<_>>();
    let Some(name) = components.pop() else {
        return false;
    };
    components
        .iter()
        .any(|component| {
            TEST_DIRECTORIES.contains(component)
                || component.ends_with(".tests")
                || (include_spec_dirs && matches!(*component, "spec" | "specs"))
        })
        || name.starts_with("test_")
        || matches!(name, "tests.rs" | "conftest.py")
        || TEST_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// What a turn did to tests that were there before it, by display path. A new test
/// changes no existing assertion and is not reported.
#[derive(Default)]
pub(super) struct ExistingTestChanges {
    /// Test items in Rust and Python files, including inline `#[cfg(test)]` modules.
    changed: Vec<String>,
    /// Test files by name that lost an original line, where the tests themselves are not known.
    possible: Vec<String>,
    /// Files that may hold tests and were not compared, which proves nothing about them.
    not_compared: Vec<String>,
}

enum Finding {
    Unchanged,
    Changed,
    Possible,
    NotCompared,
}

pub(super) fn changed_existing_tests(
    files: Vec<(String, String, Option<String>)>,
    cancellation: &CancellationToken,
    deadline: Instant,
) -> ExistingTestChanges {
    let stopped = || cancellation.is_cancelled() || Instant::now() >= deadline;
    let mut result = ExistingTestChanges::default();
    for (path, before, after) in files {
        let list = match compare(&path, &before, after.as_deref(), deadline, &stopped) {
            Finding::Unchanged => continue,
            Finding::Changed => &mut result.changed,
            Finding::Possible => &mut result.possible,
            Finding::NotCompared => &mut result.not_compared,
        };
        list.push(path);
    }
    result
}

fn compare(
    path: &str,
    before: &str,
    after: Option<&str>,
    deadline: Instant,
    stopped: &impl Fn() -> bool,
) -> Finding {
    let named_as_test = conventional_test_path(path, true);
    let has_outline = Path::new(path).extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("rs") || extension.eq_ignore_ascii_case("py")
    });
    if !named_as_test && !has_outline {
        return Finding::Unchanged;
    }
    if stopped() {
        return Finding::NotCompared;
    }
    // A spec directory can contain production schemas. For supported languages use
    // actual test scopes; the path decides only where there is no outline.
    match existing_tests_changed(path, before, after, conventional_test_path(path, false), deadline) {
        Some(true) => Finding::Changed,
        Some(false) => Finding::Unchanged,
        None if !named_as_test => Finding::NotCompared,
        None => match rewrites_original_lines(before, after, stopped) {
            Some(true) => Finding::Possible,
            Some(false) => Finding::Unchanged,
            None => Finding::NotCompared,
        },
    }
}

/// Whether an original line is missing or out of order. `None` if it was stopped before.
fn rewrites_original_lines(
    mut before: &str,
    after: Option<&str>,
    stopped: &impl Fn() -> bool,
) -> Option<bool> {
    // Match similar's line tokens (LF, CRLF and lone CR, retaining the
    // terminator), but walk lazily so we can stop between comparisons.
    fn next_line<'a>(remaining: &mut &'a str) -> Option<&'a str> {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining.find(['\r', '\n']).map_or(remaining.len(), |index| {
            if remaining.as_bytes()[index..].starts_with(b"\r\n") {
                index + 2
            } else {
                index + 1
            }
        });
        let (line, rest) = remaining.split_at(end);
        *remaining = rest;
        Some(line)
    }

    let Some(mut remaining) = after else {
        return Some(true);
    };
    // Each original line must survive in order, including repeat occurrences.
    while let Some(line) = next_line(&mut before) {
        loop {
            if stopped() {
                return None;
            }
            match next_line(&mut remaining) {
                Some(candidate) if candidate == line => break,
                Some(_) => {}
                None => return Some(true),
            }
        }
    }
    Some(false)
}

impl ExistingTestChanges {
    pub(super) fn not_compared(paths: Vec<String>) -> Self {
        Self { not_compared: paths, ..Self::default() }
    }

    /// An edited or removed existing test can change what the suite asserts, and a
    /// final answer need not mention it, so completion names those files.
    pub(super) fn advisories(&self) -> impl Iterator<Item = String> {
        [
            (TESTS_CHANGED, &self.changed),
            (TEST_FILES_CHANGED, &self.possible),
            (TESTS_NOT_COMPARED, &self.not_compared),
        ]
        .into_iter()
        .filter(|(_, paths)| !paths.is_empty())
        .map(|(label, paths)| format!("{label} {}.", bounded_path_list(paths)))
    }
}

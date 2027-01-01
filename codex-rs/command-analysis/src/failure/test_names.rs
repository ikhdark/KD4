//! Finds the names of failed tests, and the sections in which a test runner repeats their output.

use std::sync::LazyLock;

use regex_lite::Regex;

/// What a line says about a test.
pub(super) enum TestLine<'a> {
    Failed(&'a str),
    /// It failed before, and passed when the runner tried it again.
    PassedOnRetry(&'a str),
    /// A summary that counts failed tests without naming them.
    SomeFailed,
}

/// The runner that prints captured output decides how the section ends.
#[derive(Clone, Copy)]
pub(super) enum Captured {
    Libtest,
    Nextest,
    Pytest,
}

pub(super) fn test_line(line: &str) -> Option<TestLine<'_>> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static FAILED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            // libtest
            r"^test (?P<libtest>.+) \.\.\. FAILED$",
            // nextest
            r"|^\s*(?:TRY \d+ )?(?:FAIL|FL\+LK|LEAK-FAIL|TIMEOUT|TMT|ABORT|SIG[A-Z]+|EXECFAIL)\s*\[[^\]]*\]",
            r"\s+(?:\(\s*\d+/\d+\)\s+)?(?P<nextest>\S.*)$",
            r"|^\s*(?:TRY \d+ PASS|FLAKY \d+/\d+)\s*\[[^\]]*\]\s+(?:\(\s*\d+/\d+\)\s+)?(?P<retried>\S.*)$",
            // pytest, unittest
            r"|^(?:FAILED|ERROR) (?P<pytest>[^\s\[]+\.py(?:::[^\s\[]+(?:\[.*?\])?)?)(?: - .*)?$",
            r"|^(?:FAIL|ERROR): (?P<unittest>\w+ \([\w.]+\))",
            // Go, Jest, Vitest, node:test, TAP
            r"|^\s*--- FAIL: (?P<go>\S+)",
            r"|^\s*● (?P<jest>.+ › .+)$",
            r"|^\s*FAIL\s+(?P<vitest>\S+ > .+)$",
            r"|^\s*✖ (?P<node>.+) \(\d[\d.]*ms\)$",
            r"|^\s*not ok \d+ - (?P<tap>.+)$",
            r"|^(?P<summary>test result: FAILED|=+ .*\b\d+ (?:failed|errors?)\b.* in [\d.]+s|[#ℹ] fail [1-9])",
        ))
        .expect("valid failed test regex")
    });
    // Every form has one of these, and most lines have none.
    if ![
        "FAIL", "ERROR", "TRY ", "FLAKY", "TIMEOUT", "TMT", "ABORT", "SIG", "●", "✖", "not ok",
        "fail", " error",
    ]
    .iter()
    .any(|mark| line.contains(mark))
    {
        return None;
    }
    let found = FAILED.captures(line)?;
    if let Some(name) = found.name("retried") {
        return Some(TestLine::PassedOnRetry(name.as_str()));
    }
    if found.name("summary").is_some() {
        return Some(TestLine::SomeFailed);
    }
    let name = (1..found.len())
        .find_map(|group| found.get(group))?
        .as_str();
    Some(TestLine::Failed(
        name.strip_suffix(" - should panic").unwrap_or(name),
    ))
}

/// The section that a line opens. What a test prints is not about the run itself.
pub(super) fn captured_section(line: &str) -> Option<Captured> {
    let trimmed = line.trim();
    let is_stream = |text: &str| text.contains("stdout") || text.contains("stderr");
    if trimmed.starts_with("---- ") && trimmed.ends_with(" ----") && is_stream(trimmed) {
        Some(Captured::Libtest)
    } else if trimmed.starts_with("--- STDOUT:")
        || trimmed.starts_with("--- STDERR:")
        || trimmed.ends_with("──") && is_stream(trimmed)
    {
        Some(Captured::Nextest)
    } else if trimmed.starts_with("==")
        && (trimmed.contains(" FAILURES ") || trimmed.contains(" ERRORS "))
    {
        Some(Captured::Pytest)
    } else {
        None
    }
}

impl Captured {
    /// Whether a line is the first after the section.
    pub(super) fn ends_at(self, line: &str) -> bool {
        match self {
            Self::Libtest => line == "failures:" || line.starts_with("test result: "),
            Self::Nextest => {
                let trimmed = line.trim_start();
                trimmed.starts_with("────")
                    || trimmed.starts_with("Summary [")
                    || trimmed.starts_with("Cancel")
                    || [
                        "PASS", "FAIL", "TRY ", "FLAKY", "TIMEOUT", "TMT", "SIG", "ABORT",
                    ]
                    .iter()
                    .any(|status| trimmed.starts_with(status) && trimmed.contains('['))
            }
            Self::Pytest => line.starts_with("===") && captured_section(line).is_none(),
        }
    }
}

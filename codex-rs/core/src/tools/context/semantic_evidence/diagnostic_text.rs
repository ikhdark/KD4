//! Owns removing volatile framing from diagnostic text.

pub(super) fn test_failure_evidence(raw_output: &[u8]) -> Option<Vec<String>> {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static FAILED_TEST: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"^(?:FAIL\s+\[\s*[^]]+\]\s+(?:\(\s*\d+/\d+\)\s+)?(?P<nextest>.+)",
            r"|test (?P<rust>.+) \.\.\. FAILED",
            r"|FAILED (?P<pytest>\S+)(?: - (?P<message>.*))?)$"
        ))
        .expect("valid failed test regex")
    });
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static RUNNER_INDEX: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r"\(\s*\d+/\d+\)\s*").expect("valid runner index regex")
    });
    let output = strip_ansi_sequences(std::str::from_utf8(raw_output).ok()?);
    let mut names = std::collections::BTreeSet::new();
    let mut diagnostics = Vec::<(String, Vec<String>)>::new();
    // Terminal statuses and summaries are evidence, not disposable framing.
    let mut statuses = Vec::new();
    let mut current = None;
    let mut section = String::new();
    for line in output.lines() {
        if let Some(captures) = FAILED_TEST.captures(line.trim()) {
            let name = captures
                .name("nextest")
                .or_else(|| captures.name("rust"))
                .or_else(|| captures.name("pytest"))?;
            names.insert(name.as_str().to_string());
            if let Some(message) = captures.name("message") {
                diagnostics.push((
                    name.as_str().to_string(),
                    vec![message.as_str().to_string()],
                ));
            }
            current = None;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("---") || trimmed.starts_with("___") {
            // nextest/libtest/pytest delimit diagnostic blocks. Retain the
            // owning test/binary rather than mixing messages across tests.
            section = RUNNER_INDEX
                .replace_all(trimmed.trim_matches(['-', '_', ' ']), "")
                .into_owned();
            current = None;
        } else if trimmed.starts_with("thread '") && trimmed.contains(" panicked at ") {
            let normalized = normalize_test_diagnostic_line(line);
            let (owner, location) = normalized.split_once(" panicked at ")?;
            diagnostics.push((format!("{section}\n{owner}"), vec![location.to_string()]));
            current = Some(diagnostics.len() - 1);
        } else if trimmed.starts_with("test result:")
            || trimmed.starts_with("Summary ")
            || ["PASS ", "SKIP ", "TIMEOUT ", "test "]
                .iter()
                .any(|prefix| trimmed.starts_with(prefix))
        {
            statuses.push(
                RUNNER_INDEX
                    .replace_all(&normalize_test_diagnostic_line(line), "")
                    .into_owned(),
            );
            current = None;
        } else {
            if let Some(index) = current {
                // Keep the whole assertion, including left/right values and
                // whitespace and identifiers. Only block order is insignificant.
                diagnostics[index].1.push(line.to_string());
            } else if trimmed.starts_with("E ") {
                diagnostics.push((section.clone(), vec![line.to_string()]));
            } else if trimmed.starts_with("run id: ") {
                // This is runner framing only outside a diagnostic block.
            } else if !trimmed.is_empty() {
                // An unaccounted line may contain another diagnostic. Do not
                // replace exact evidence with an incomplete parsed identity.
                return None;
            }
        }
    }
    if names.is_empty() || diagnostics.is_empty() {
        return None;
    }
    diagnostics.sort();
    statuses.sort();
    Some(vec![format!(
        "test-failures-v3:{}",
        crate::tool_history::sha256(
            serde_json::to_vec(&(names, diagnostics, statuses))
                .ok()?
                .as_slice()
        )
    )])
}

fn normalize_test_diagnostic_line(line: &str) -> String {
    if ["left:", "right:", "expected:", "actual:"]
        .iter()
        .any(|prefix| line.trim_start().starts_with(prefix))
    {
        return line.to_string();
    }
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static VOLATILE: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"(?P<duration>^\s*(?:FAIL|PASS|SKIP|TIMEOUT)\s+\[)\s*\d+(?:\.\d+)?s\]",
            r"|(?P<thread>^thread '[^']*') \(\d+\)"
        ))
        .expect("valid test diagnostic regex")
    });
    VOLATILE
        .replace_all(
            &normalize_command_diagnostic_line(line),
            "${duration}${thread}<volatile>",
        )
        .into_owned()
}

/// Normalize only recognizable producer framing. Durations in source, diffs,
/// application data, or assertion messages remain substantive evidence.
fn normalize_command_diagnostic_line(line: &str) -> String {
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static RUNNER_DURATION: std::sync::LazyLock<regex_lite::Regex> =
        std::sync::LazyLock::new(|| {
            regex_lite::Regex::new(concat!(
                r"^(?P<prefix>\s*(?:",
                r"test result: (?:ok|FAILED)\. .+; finished in ",
                r"|Finished (?:test|(?:`[^`]+`|\w+) profile.*) in ",
                r"|(?:=+\s*)?\d+ (?:passed|failed|skipped|error|errors|xfailed|xpassed)",
                r"(?:, \d+ (?:passed|failed|skipped|error|errors|xfailed|xpassed))* in ",
                r"|Summary \[\s*)",
                r")(?P<duration>\d+(?:\.\d+)?(?:ms|s| seconds?))",
                r"(?P<suffix>\s*(?:=+)?|\].*)$"
            ))
            .expect("valid runner duration regex")
        });
    #[expect(
        clippy::expect_used,
        reason = "the regex is a fixed source literal, not runtime input"
    )]
    static LOG_TIMESTAMP: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(concat!(
            r"^(?P<prefix>\s*)",
            r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?",
            r"(?P<suffix>\s+(?:TRACE|DEBUG|INFO|WARN|ERROR|trace|debug|info|warn|error)\b.*)$"
        ))
        .expect("valid diagnostic log prefix regex")
    });
    let trimmed = line.trim_start();
    let runner = trimmed.starts_with("test result: ")
        || trimmed.starts_with("Finished ")
        || trimmed.starts_with("Summary [")
        || trimmed.starts_with('=')
        || trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let timestamp = trimmed.as_bytes().get(4) == Some(&b'-')
        && trimmed.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let line = if runner {
        RUNNER_DURATION.replace(line, "${prefix}<time>${suffix}")
    } else {
        std::borrow::Cow::Borrowed(line)
    };
    if timestamp {
        LOG_TIMESTAMP
            .replace(&line, "${prefix}<time>${suffix}")
            .into_owned()
    } else {
        line.into_owned()
    }
}

/// Stop-hook claims may contain measurements, deadlines and timestamps. Only
/// recognizable diagnostic framing is volatile, not arbitrary temporal values.
pub(crate) fn normalize_observation_text(text: &str) -> String {
    normalize_tool_failure_text(text)
}

pub(crate) fn normalize_tool_failure_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let (body, newline) = line
            .strip_suffix('\n')
            .map_or((line, ""), |body| (body, "\n"));
        let body = normalize_command_diagnostic_line(body);
        // Preserve diagnostic ownership, replacing only numeric coordinates.
        // A linear scan avoids the greedy multiline regex's backtracking on
        // long source/log lines, and never collapses ordinary numeric facts.
        // Compiler locations are carried by an arrow-prefixed field. A
        // path-looking substring in an assertion or application value is data.
        let location_field = body.trim_start().strip_prefix("--> ")
            .or_else(|| body.trim_start().strip_prefix("::: "));
        let location = location_field.and_then(|field| {
            let base = body.len() - field.len();
            field.rmatch_indices(':').find_map(|(at, _)| {
            let start = base + at;
            let owner = &body[..start];
            if field[..at].contains(['"', '\'']) { return None; }
            if ![
                ".rs", ".py", ".js", ".ts", ".tsx", ".jsx", ".c", ".cpp", ".h", ".java",
            ]
            .iter()
            .any(|extension| owner.ends_with(extension))
            {
                return None;
            }
            let bytes = body.as_bytes();
            let mut end = start + 1;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == start + 1 {
                return None;
            }
            if bytes.get(end) == Some(&b':') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
                end += 1;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
            }
            body[end..].trim().is_empty().then_some(start..end)
            })
        });
        if let Some(location) = location {
            normalized.push_str(&body[..location.start]);
            normalized.push_str(":<location>");
            normalized.push_str(&body[location.end..]);
        } else {
            normalized.push_str(&body);
        }
        normalized.push_str(newline);
    }
    normalized
}

pub(in crate::tools::context) fn strip_ansi_sequences(line: &str) -> String {
    let mut stripped = String::with_capacity(line.len());
    let mut characters = line.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            stripped.push(character);
            continue;
        }
        if characters.peek() != Some(&'[') {
            continue;
        }
        characters.next();
        for character in characters.by_ref() {
            if ('@'..='~').contains(&character) {
                break;
            }
        }
    }
    stripped
}

use super::OutputDiagnosticClass;

/// First line of a Python traceback, in the lower case that classifiers compare in.
pub const PYTHON_TRACEBACK_HEADER: &str = "traceback (most recent call last):";

/// Classifies raw producer output for tools that do not have a stronger native
/// diagnostic signal. Model projection consumes the resulting enum rather than
/// parsing a rendered response.
pub fn classify_diagnostic(output_text: &str) -> OutputDiagnosticClass {
    if is_high_signal_diagnostic(output_text) {
        OutputDiagnosticClass::HighSignal
    } else {
        OutputDiagnosticClass::Normal
    }
}

fn is_high_signal_diagnostic(output_text: &str) -> bool {
    let mut lines = output_text.lines().peekable();
    while let Some(line) = lines.next() {
        let line = line.trim_start();
        let failure_list = line.eq_ignore_ascii_case("failures:") && {
            while lines.peek().is_some_and(|next| next.trim().is_empty()) {
                lines.next();
            }
            lines
                .peek()
                .is_some_and(|next| next.len() > next.trim_start().len())
        };
        let compiler_error = line.match_indices(':').any(|(index, _)| {
            let (before, after) = line.split_at(index);
            // Rust paths such as serde::de::Error::custom are source text,
            // not diagnostic labels. Keep location-prefixed single colons.
            if before.ends_with(':') || after.starts_with("::") {
                return false;
            }
            let part = before.rsplit(':').next().unwrap_or_default().trim_start();
            part.eq_ignore_ascii_case("error")
                || part.eq_ignore_ascii_case("warning")
                || ["error ts", "error msb"].iter().any(|prefix| {
                    strip_prefix_ascii_case(part, prefix).is_some_and(|code| {
                        !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit())
                    })
                })
        });
        let rust_panic = strip_prefix_ascii_case(line, "thread '").is_some_and(|rest| {
            rest.split_once('\'').is_some_and(|(name, message)| {
                !name.is_empty() && strip_prefix_ascii_case(message, " panicked at").is_some()
            })
        });
        if compiler_error
            || rust_panic
            || line.eq_ignore_ascii_case("FAILED")
            || failure_list
            || line.eq_ignore_ascii_case("caused by:")
            || [
                "stack backtrace:",
                PYTHON_TRACEBACK_HEADER,
                "error[e",
                "npm err!",
                "test result: failed",
                "assertionerror",
                "segmentation fault",
            ]
            .iter()
            .any(|prefix| strip_prefix_ascii_case(line, prefix).is_some())
        {
            return true;
        }
    }
    false
}

fn strip_prefix_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

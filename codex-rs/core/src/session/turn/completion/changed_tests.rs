//! Owns detecting that a turn edited tests which already existed.

use tokio_util::sync::CancellationToken;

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

/// Display paths of existing files whose existing tests this turn edited or
/// removed: test items in Rust and Python outlines, including inline
/// `#[cfg(test)]` modules, or conventional test files. Adding a test changes
/// no existing assertion and is not reported.
#[derive(Default)]
pub(super) struct ExistingTestChanges {
    pub(super) changed: Vec<String>,
    pub(super) possible: Vec<String>,
    pub(super) incomplete: Vec<(String, &'static str)>,
}

pub(super) fn changed_existing_tests(
    files: Vec<(String, String, Option<String>)>,
    cancellation: &CancellationToken,
    deadline: std::time::Instant,
) -> ExistingTestChanges {
    let check = || {
        if cancellation.is_cancelled() {
            Err("analysis_cancelled")
        } else if std::time::Instant::now() >= deadline {
            Err("shared_analysis_budget_exhausted")
        } else {
            Ok(())
        }
    };
    let analyze_file = |path: &str, before: &str, after: Option<&str>| {
        check()?;
        // A spec directory can contain production schemas. For supported
        // languages use actual test scopes; keep the path fallback on errors.
        let conventional = conventional_test_path(path, false);
        check()?;
        // The outline API observes the deadline inside the parser; check turn
        // cancellation again before using its result or starting the fallback.
        let outline =
            codex_tool_artifacts::source::code_sections::existing_tests_changed(path, before, after, conventional, deadline);
        check()?;
        match outline {
            Ok(changed) => Ok((changed, false, None)),
            Err(gap) => {
                // A failed/unsupported outline is not evidence of unchanged
                // tests. Keep the conventional-file fallback and expose its
                // uncertainty separately, without blaming an unproven edit.
                let conventional = conventional || conventional_test_path(path, true);
                let possible = conventional && rewrites_original_lines(before, after, check)?;
                let incomplete =
                    (conventional || path.rsplit_once('.').is_some_and(|(_, ext)|
                        ext.eq_ignore_ascii_case("rs") || ext.eq_ignore_ascii_case("py")))
                        .then(|| gap.label());
                Ok((false, possible, incomplete))
            }
        }
    };

    let mut result = ExistingTestChanges::default();
    let mut files = files.into_iter();
    while let Some((path, before, after)) = files.next() {
        match analyze_file(&path, &before, after.as_deref()) {
            Ok((changed, possible, incomplete)) => {
                if changed {
                    result.changed.push(path.clone());
                } else if possible {
                    result.possible.push(path.clone());
                }
                if let Some(gap) = incomplete {
                    result.incomplete.push((path, gap));
                }
            }
            Err(cutoff) => {
                // These paths were not fully analyzed, not proved unchanged.
                result.incomplete.push((path, cutoff));
                result
                    .incomplete
                    .extend(files.map(|(path, ..)| (path, cutoff)));
                break;
            }
        }
    }
    result
}

fn rewrites_original_lines(
    mut before: &str,
    after: Option<&str>,
    check: impl Fn() -> Result<(), &'static str>,
) -> Result<bool, &'static str> {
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

    check()?;
    let Some(mut remaining) = after else {
        return Ok(true);
    };
    // Each original line must survive in order, including repeat occurrences.
    while let Some(line) = next_line(&mut before) {
        check()?;
        loop {
            let candidate = next_line(&mut remaining);
            check()?;
            match candidate {
                Some(candidate) if candidate == line => break,
                Some(_) => check()?,
                None => return Ok(true),
            }
        }
        check()?;
    }
    Ok(false)
}

/// An edited or removed existing test can change what the suite asserts, and
/// a final answer need not mention it, so completion names those files.
pub(super) fn changed_tests_advisory(paths: &[String]) -> Option<String> {
    (!paths.is_empty()).then(|| {
        format!(
            "This turn modified or deleted existing test files; review any changed expectations or execution policy: {}.",
            serde_json::to_string(paths).unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
        )
    })
}

pub(super) fn incomplete_test_evidence_advisory(paths: &[(String, &'static str)]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let mut by_reason = std::collections::BTreeMap::<_, Vec<&str>>::new();
    for (path, reason) in paths {
        by_reason.entry(*reason).or_default().push(path.as_str());
    }
    Some(format!(
        "Existing-test evidence could not be fully assessed; paths by analysis gap: {}. Do not treat this as proof that tests were unchanged or attribute uncertain edits to this turn.",
        serde_json::to_string(&by_reason).unwrap_or_else(|error| panic!("path inventory is JSON serializable: {error:?}"))
    ))
}

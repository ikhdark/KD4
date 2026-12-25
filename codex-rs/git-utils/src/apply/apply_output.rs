//! Owns classifying the paths named in git apply output as applied, skipped or conflicted.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use super::patch_paths::unescape_c_bytes;

// ============ Parser ported from VS Code (TS) ============

fn unescape_c_string(input: &str) -> String {
    String::from_utf8_lossy(&unescape_c_bytes(input)).into_owned()
}

/// Parse `git apply` output into applied/skipped/conflicted path groupings.
pub(super) fn parse_git_apply_output(
    stdout: &str,
    stderr: &str,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut applied = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    let mut conflicted = BTreeSet::new();

    fn path_from_capture(captures: regex::Captures<'_>) -> Option<String> {
        let raw = captures.name("path")?.as_str();
        let path = if let Some(quoted) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            // Git's narration uses a raw pathname within single quotes.
            quoted.to_owned()
        } else if let Some(quoted) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            unescape_c_string(quoted)
        } else {
            raw.to_owned()
        };
        (!path.is_empty()).then_some(path)
    }

    static APPLIED_CLEAN: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^Applied patch(?: to)?\\s+(?P<path>.+?)\\s+cleanly\\.?$"));
    static APPLIED_CONFLICTS: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^Applied patch(?: to)?\\s+(?P<path>.+?)\\s+with conflicts\\.?$")
    });
    static APPLYING_WITH_REJECTS: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^Applying patch\\s+(?P<path>.+?)\\s+with\\s+\\d+\\s+rejects?\\.{0,3}$")
    });
    static UNMERGED_LINE: LazyLock<Regex> = LazyLock::new(|| regex_ci("^U\\s+(?P<path>.+)$"));
    static PATCH_FAILED: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+patch failed:\\s+(?P<path>.+?):\\d+$"));
    static DOES_NOT_APPLY: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+patch does not apply$"));
    static INDEX_MISMATCH: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+does not match index\\b"));
    static NOT_IN_INDEX: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+does not exist in index\\b"));
    static ALREADY_EXISTS_WT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+(?P<path>.+?)\\s+already exists in (?:the )?working directory\\b")
    });
    static FILE_EXISTS: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+patch failed:\\s+(?P<path>.+?)\\s+File exists"));
    static RENAMED_DELETED: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+path\\s+(?P<path>.+?)\\s+has been renamed\\/deleted")
    });
    static CANNOT_APPLY_BINARY: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^error:\\s+cannot apply binary patch to\\s+(?P<path>.+?)\\s+without full index line$",
        )
    });
    static BINARY_DOES_NOT_APPLY: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+binary patch does not apply to\\s+(?P<path>.+?)$")
    });
    static BINARY_INCORRECT_RESULT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^error:\\s+binary patch to\\s+(?P<path>.+?)\\s+creates incorrect result\\b",
        )
    });
    static CANNOT_READ_CURRENT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+cannot read the current contents of\\s+(?P<path>.+?)$")
    });
    static SKIPPED_PATCH: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^Skipped patch\\s+(?P<path>.+?)\\.$"));
    static CANNOT_MERGE_BINARY_WARN: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^warning:\\s*Cannot merge binary files:\\s+(?P<path>.+?)\\s+\\(ours\\s+vs\\.\\s+theirs\\)",
        )
    });

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(path) = APPLIED_CLEAN.captures(line).and_then(path_from_capture) {
            applied.insert(path);
            continue;
        }
        if let Some(path) = APPLIED_CONFLICTS
            .captures(line)
            .or_else(|| APPLYING_WITH_REJECTS.captures(line))
            .or_else(|| UNMERGED_LINE.captures(line))
            .or_else(|| CANNOT_MERGE_BINARY_WARN.captures(line))
            .and_then(path_from_capture)
        {
            conflicted.insert(path);
            continue;
        }
        if let Some(path) = PATCH_FAILED
            .captures(line)
            .or_else(|| DOES_NOT_APPLY.captures(line))
            .or_else(|| INDEX_MISMATCH.captures(line))
            .or_else(|| NOT_IN_INDEX.captures(line))
            .or_else(|| ALREADY_EXISTS_WT.captures(line))
            .or_else(|| FILE_EXISTS.captures(line))
            .or_else(|| RENAMED_DELETED.captures(line))
            .or_else(|| CANNOT_APPLY_BINARY.captures(line))
            .or_else(|| BINARY_DOES_NOT_APPLY.captures(line))
            .or_else(|| BINARY_INCORRECT_RESULT.captures(line))
            .or_else(|| CANNOT_READ_CURRENT.captures(line))
            .or_else(|| SKIPPED_PATCH.captures(line))
            .and_then(path_from_capture)
        {
            skipped.insert(path);
        }
        // Pathless fallback and errors do not establish a per-path outcome.
    }

    // Explicit conflict evidence cannot be demoted by narration for another
    // patch section (including a second section about the same pathname).
    for path in &conflicted {
        applied.remove(path);
        skipped.remove(path);
    }
    for path in &applied {
        skipped.remove(path);
    }

    (
        applied.into_iter().collect(),
        skipped.into_iter().collect(),
        conflicted.into_iter().collect(),
    )
}

fn regex_ci(pat: &str) -> Regex {
    Regex::new(&format!("(?i){pat}")).unwrap_or_else(|e| panic!("invalid regex: {e}"))
}

use std::fmt::Write as _;
use std::time::Duration;
use sha1::digest::Output;

use super::TrackedContent;
use super::TrackedPath;
use super::TurnDiffTracker;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const DEV_NULL: &str = "/dev/null";
// Normal edits finish well within 100 ms; pathological inputs fall back to a coarse,
// content-exact diff without stalling tool completion.
const DIFF_TIMEOUT: Duration = Duration::from_millis(100);

impl TurnDiffTracker {
    pub(super) fn render_diff(
        &self,
        left_path: &TrackedPath,
        left_content: Option<&TrackedContent>,
        right_path: &TrackedPath,
        right_content: Option<&TrackedContent>,
    ) -> Option<String> {
        self.render_diff_named(left_path, left_content, right_path, right_content,
            &self.display_path(left_path), &self.display_path(right_path))
    }

    pub(super) fn render_diff_named(
        &self,
        left_path: &TrackedPath,
        left_content: Option<&TrackedContent>,
        right_path: &TrackedPath,
        right_content: Option<&TrackedContent>,
        left_display: &str,
        right_display: &str,
    ) -> Option<String> {
        let left_text = left_content.map(|content| content.content.as_str());
        let right_text = right_content.map(|content| content.content.as_str());
        if left_text == right_text && (left_path == right_path || left_text.is_none()) {
            return None;
        }

        let left_header = git_quote_path(&format!("a/{left_display}"));
        let right_header = git_quote_path(&format!("b/{right_display}"));
        let mut diff = format!("diff --git {left_header} {right_header}\n");
        if left_path != right_path {
            // Git also needs the move metadata when this patch edits the file.
            if left_text == right_text {
                diff.push_str("similarity index 100%\n");
            }
            let _ = writeln!(diff, "rename from {}", git_quote_path(left_display));
            let _ = writeln!(diff, "rename to {}", git_quote_path(right_display));
            if left_text == right_text {
                return Some(diff);
            }
        }
        let left_oid = left_content.map_or(ZERO_OID, |content| {
            content
                .blob_oid
                .get_or_init(|| git_blob_oid(content.content.as_bytes()))
                .as_str()
        });
        let right_oid = right_content.map_or(ZERO_OID, |content| {
            content
                .blob_oid
                .get_or_init(|| git_blob_oid(content.content.as_bytes()))
                .as_str()
        });
        match (left_content, right_content) {
            (None, Some(_)) => {
                if let Some(mode) = right_content
                    .and_then(|content| content.mode.as_deref())
                    .or_else(|| self.file_mode(right_path))
                {
                    let _ = writeln!(diff, "new file mode {mode}");
                }
            }
            (Some(_), None) => {
                if let Some(mode) = left_content
                    .and_then(|content| content.mode.as_deref())
                    .or_else(|| self.file_mode(left_path))
                {
                    let _ = writeln!(diff, "deleted file mode {mode}");
                }
            }
            (Some(_), Some(_)) => {}
            (None, None) => return None,
        }

        let _ = writeln!(diff, "index {left_oid}..{right_oid}");

        let old_header = if left_text.is_some() {
            left_header
        } else {
            DEV_NULL.to_string()
        };
        let new_header = if right_text.is_some() {
            right_header
        } else {
            DEV_NULL.to_string()
        };

        let mut config = similar::TextDiff::configure();
        config.timeout(DIFF_TIMEOUT);
        // Git records are LF-framed. Bare CR is payload, not a line separator.
        let old_lines = left_text.unwrap_or("").split_inclusive('\n').collect::<Vec<_>>();
        let new_lines = right_text.unwrap_or("").split_inclusive('\n').collect::<Vec<_>>();
        let changes = config.diff_slices(&old_lines, &new_lines);
        let _ = writeln!(diff, "--- {old_header}\n+++ {new_header}");
        for group in changes.grouped_ops(3) {
            let first = group.first()?;
            let last = group.last()?;
            let old = first.old_range().start..last.old_range().end;
            let new = first.new_range().start..last.new_range().end;
            let _ = writeln!(diff, "@@ -{} +{} @@", git_hunk_range(old), git_hunk_range(new));
            for op in group {
                for change in changes.iter_changes(&op) {
                    diff.push(match change.tag() {
                        similar::ChangeTag::Equal => ' ',
                        similar::ChangeTag::Delete => '-',
                        similar::ChangeTag::Insert => '+',
                    });
                    let line = change.value();
                    diff.push_str(line);
                    if !line.ends_with('\n') {
                        diff.push_str("\n\\ No newline at end of file\n");
                    }
                }
            }
        }
        Some(diff)
    }

    pub(super) fn file_mode(&self, path: &TrackedPath) -> Option<&str> {
        // A recreated pathname or a later index entry cannot supply the mode
        // of historical content. Only mutation receipts own this metadata.
        self.patch_modes.get(path).map(String::as_str)
    }


    pub(super) fn display_path(&self, path: &TrackedPath) -> String {
        let display = self.relative_workspace_path(path).unwrap_or_else(|| {
            self.native_patch_paths
                .get(path)
                .and_then(Option::as_ref)
                .map_or(path.path.as_path(), |native| native.as_path())
                .to_string_lossy()
                .into_owned()
        });
        if self.display_roots_by_environment.len() > 1 && !path.environment_id.is_empty() {
            format!("{}/{display}", path.environment_id)
        } else {
            display
        }
    }

    /// Review display only; never a replay target. None when no exact absolute
    /// text form is known.
    pub(super) fn absolute_review_path(&self, path: &TrackedPath) -> Option<String> {
        let native = match self.native_patch_paths.get(path) {
            Some(native) => native.as_ref()?.as_path(),
            None if path.path.is_absolute() => path.path.as_path(),
            None => return None,
        };
        let text = native.to_str()?;
        Some(if cfg!(windows) { text.replace('\\', "/") } else { text.to_string() })
    }

    pub(super) fn relative_workspace_path(&self, path: &TrackedPath) -> Option<String> {
        let relative = if let Some(native) = self.native_patch_paths.get(path)
            && let Some(cwd) = self.native_patch_cwds.get(&path.environment_id)
        {
            native.as_ref()?.as_path().strip_prefix(cwd.as_path()).ok()?
        } else {
            match self.display_roots_by_environment.get(&path.environment_id) {
                Some(root) => path.path.strip_prefix(root).ok()?,
                None if path.path.is_relative() => &path.path,
                None => return None,
            }
        };
        let text = relative.to_str()?;
        let relative = if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.to_string()
        };
        // Never save an absolute or parent-traversing machine replay target.
        if relative.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
            return None;
        }
        Some(relative)
    }
}

fn git_quote_path(path: &str) -> String {
    if !path.bytes().any(|byte| !(32..127).contains(&byte) || matches!(byte, b'"' | b'\\')) {
        return path.to_string();
    }
    let mut quoted = String::from("\"");
    for byte in path.bytes() {
        match byte {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            32..=126 => quoted.push(char::from(byte)),
            _ => { let _ = write!(quoted, "\\{byte:03o}"); }
        }
    }
    quoted.push('"');
    quoted
}

fn git_hunk_range(range: std::ops::Range<usize>) -> String {
    match range.len() {
        0 => format!("{},0", range.start),
        1 => (range.start + 1).to_string(),
        len => format!("{},{}", range.start + 1, len),
    }
}

fn git_blob_oid(data: &[u8]) -> String {
    hex::encode(git_blob_sha1_hex_bytes(data))
}

/// Compute the Git SHA-1 blob object ID for the given content (bytes).
fn git_blob_sha1_hex_bytes(data: &[u8]) -> Output<sha1::Sha1> {
    let header = format!("blob {}\0", data.len());
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finalize()
}

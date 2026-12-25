//! Hash-bound, secondary line alignment over complete retained snapshots.

use super::ReadToolOutputError;
use super::SnapshotReadLimit;
use super::ToolOutputSnapshot;
use super::load_tool_output_snapshot_with_limit;
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_SOURCE_BYTES: usize = 1024 * 1024;
// Names `MAX_SOURCE_BYTES`; the read limit takes only static text.
const SOURCE_TOO_LARGE: &str = "line map source exceeds 1 MiB; no partial map delivered";
pub const MAX_REQUEST_LINES: usize = 1000;
const MAX_SOURCE_LINES: usize = 20_000;
const CANCELLED_MESSAGE: &str = "line map cancelled; no mapping delivered";

#[derive(Serialize)]
pub(crate) struct LineMapSource {
    artifact_id: String,
    canonical_sha256: String,
    canonical_bytes: u64,
    total_lines: usize,
}

crate::status::artifact_status!(LineMappingStatus {
    Mapped => "mapped",
    Ambiguous => "ambiguous",
    Unmapped => "unmapped",
});

impl LineMappingStatus {
    fn reason(self) -> &'static str {
        match self {
            Self::Mapped => "unique_equal_line_in_ordered_diff",
            Self::Ambiguous => "duplicate_or_unaligned_equal_text",
            Self::Unmapped => "deleted_or_replaced",
        }
    }
}

#[derive(Serialize)]
pub(crate) struct LineMapping {
    before_line: usize,
    after_line: Option<usize>,
    status: LineMappingStatus,
    reason: &'static str,
}

#[derive(Serialize)]
pub struct LineMap {
    before: LineMapSource,
    after: LineMapSource,
    mappings: Vec<LineMapping>,
    semantics: &'static str,
    limitations: [&'static str; 2],
}

fn line_request_range() -> String {
    format!("request an inclusive before-line range of 1..{MAX_REQUEST_LINES} lines")
}

fn too_many_source_lines() -> String {
    format!("line map source exceeds {MAX_SOURCE_LINES} lines")
}

fn refused(message: impl Into<String>) -> ReadToolOutputError {
    ReadToolOutputError::Io(message.into())
}

fn check_cancelled(cancellation: &CancellationToken) -> Result<(), ReadToolOutputError> {
    if cancellation.is_cancelled() {
        Err(refused(CANCELLED_MESSAGE))
    } else {
        Ok(())
    }
}

const LINE_MAP_NEEDS_COMPLETE_CAPTURES: &str =
    "line maps require authenticated complete captures without gaps";
const LINE_MAP_HASH_MISMATCH: &str = "line map SHA-256 mismatch; use the exact before/after canonical hashes";

async fn load_source(
    home: &Path,
    thread: &str,
    artifact_id: &str,
    expected_sha256: &str,
    cancellation: &CancellationToken,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    let snapshot = load_tool_output_snapshot_with_limit(
        home,
        thread,
        artifact_id,
        Some(SnapshotReadLimit {
            max_bytes: MAX_SOURCE_BYTES,
            cancellation: cancellation.clone(),
            cancelled_message: CANCELLED_MESSAGE,
            oversized_message: SOURCE_TOO_LARGE,
        }),
    )
    .await?;
    let meta = &snapshot.metadata;
    if snapshot.authenticity() != crate::HistoricalAuthenticity::Authenticated
        || !meta.coverage_complete()
        || meta.canonical_bytes != meta.retained_bytes
        || meta.canonical_bytes != snapshot.bytes.len() as u64
    {
        return Err(refused(
            LINE_MAP_NEEDS_COMPLETE_CAPTURES,
        ));
    }
    if !meta.canonical_sha256.eq_ignore_ascii_case(expected_sha256) {
        return Err(refused(
            LINE_MAP_HASH_MISMATCH,
        ));
    }
    Ok(snapshot)
}

fn source(snapshot: &ToolOutputSnapshot, total_lines: usize) -> LineMapSource {
    LineMapSource {
        artifact_id: snapshot.metadata.artifact_id.clone(),
        canonical_sha256: snapshot.metadata.canonical_sha256.clone(),
        canonical_bytes: snapshot.metadata.canonical_bytes,
        total_lines,
    }
}

const LINE_MAP_HASH_FORM: &str = "before_sha256 and after_sha256 must be 64 hexadecimal digits";

pub async fn map_lines(
    home: &Path,
    thread: &str,
    (before_id, before_sha256): (&str, &str),
    (after_id, after_sha256): (&str, &str),
    (start_line, end_line): (usize, usize),
    cancellation: &CancellationToken,
) -> Result<LineMap, ReadToolOutputError> {
    if start_line == 0 || end_line < start_line || end_line - start_line >= MAX_REQUEST_LINES {
        return Err(refused(line_request_range()));
    }
    for hash in [before_sha256, after_sha256] {
        if !codex_utils_string::is_sha256_hex(hash) {
            return Err(refused(
                LINE_MAP_HASH_FORM,
            ));
        }
    }
    check_cancelled(cancellation)?;
    let before = load_source(home, thread, before_id, before_sha256, cancellation).await?;
    check_cancelled(cancellation)?;
    let after = load_source(home, thread, after_id, after_sha256, cancellation).await?;
    check_cancelled(cancellation)?;
    let cancellation = cancellation.clone();
    // Keep bounded diff CPU work off the async executor. Cancellation discards
    // its result; the diff timeout bounds the non-interruptible portion.
    tokio::task::spawn_blocking(move || {
        check_cancelled(&cancellation)?;
        let old = std::str::from_utf8(&before.bytes)
            .map_err(|_| refused("before source is not UTF-8"))?;
        let new =
            std::str::from_utf8(&after.bytes).map_err(|_| refused("after source is not UTF-8"))?;
        // LF-only splitting preserves CRLF, lone CR and final-terminator bytes.
        let old_lines: Vec<_> = old.split_inclusive('\n').collect();
        let new_lines: Vec<_> = new.split_inclusive('\n').collect();
        if old_lines.len() > MAX_SOURCE_LINES || new_lines.len() > MAX_SOURCE_LINES {
            return Err(refused(too_many_source_lines()));
        }
        if end_line > old_lines.len() {
            return Err(refused("before-line range extends past EOF"));
        }
        let mut old_counts = HashMap::<&str, usize>::new();
        let mut new_counts = HashMap::<&str, usize>::new();
        for line in &old_lines {
            *old_counts.entry(line).or_default() += 1;
        }
        for line in &new_lines {
            *new_counts.entry(line).or_default() += 1;
        }
        let mut config = similar::TextDiff::configure();
        config.timeout(std::time::Duration::from_millis(100));
        // diff_slices uses our LF-only coordinates, not the library's broader
        // newline tokenizer. A timeout may coarsen the diff, never invent equality.
        let diff = config.diff_slices(&old_lines, &new_lines);
        let mut mappings = Vec::with_capacity(end_line - start_line + 1);
        for change in diff.iter_all_changes() {
            check_cancelled(&cancellation)?;
            let Some(index) = change.old_index() else {
                continue;
            };
            if index + 1 < start_line || index + 1 > end_line {
                continue;
            }
            let line = old_lines[index];
            let duplicate = old_counts[line] > 1 || new_counts.get(line).copied().unwrap_or(0) > 1;
            let equal = change.tag() == similar::ChangeTag::Equal;
            let (status, after_line) = if equal && !duplicate {
                (LineMappingStatus::Mapped, change.new_index().map(|i| i + 1))
            } else if equal || new_counts.contains_key(line) {
                (LineMappingStatus::Ambiguous, None)
            } else {
                (LineMappingStatus::Unmapped, None)
            };
            mappings.push(LineMapping {
                before_line: index + 1,
                after_line,
                status,
                reason: status.reason(),
            });
        }
        check_cancelled(&cancellation)?;
        Ok(LineMap {
            before: source(&before, old_lines.len()),
            after: source(&after, new_lines.len()),
            mappings,
            semantics: "exact_text_alignment_only",
            limitations: [
                "not_moved_code_identity",
                "not_current_filesystem_freshness",
            ],
        })
    })
    .await
    .map_err(|error| refused(format!("line mapping failed: {error}")))?
}

use crate::events::CodexAcceptedLineFingerprintsEventParams;
use crate::events::CodexAcceptedLineFingerprintsEventRequest;
use crate::events::TrackEventRequest;
use codex_git_utils::canonicalize_git_remote_url;
use codex_git_utils::get_git_remote_urls_assume_git_repo;
use sha1::Digest;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceptedLineCounts {
    pub(crate) accepted_added_lines: u64,
    pub(crate) accepted_deleted_lines: u64,
}

pub(crate) struct AcceptedLineFingerprintEventInput {
    pub(crate) event_type: &'static str,
    pub(crate) turn_id: String,
    pub(crate) thread_id: String,
    pub(crate) product_surface: Option<String>,
    pub(crate) model_slug: Option<String>,
    pub(crate) completed_at: u64,
    pub(crate) repo_hash: Option<String>,
    pub(crate) accepted_added_lines: u64,
    pub(crate) accepted_deleted_lines: u64,
}

pub(crate) fn accepted_line_counts_from_unified_diff(unified_diff: &str) -> AcceptedLineCounts {
    let mut remaining = None;
    let mut accepted_added_lines = 0;
    let mut accepted_deleted_lines = 0;

    for line in unified_diff.lines() {
        if line.starts_with("diff --git ") {
            remaining = None;
        } else if let Some(header) = line.strip_prefix("@@ ") {
            remaining = unified_diff_hunk_lengths(header);
        } else if let Some((old, new)) = remaining {
            // A range is exhausted by actual hunk records, not by recognizing
            // header-shaped content such as a deletion whose text begins "--".
            remaining = match line.as_bytes().first() {
                Some(b'+') if new != 0 => {
                    accepted_added_lines += 1;
                    Some((old, new - 1))
                }
                Some(b'-') if old != 0 => {
                    accepted_deleted_lines += 1;
                    Some((old - 1, new))
                }
                Some(b' ') if old != 0 && new != 0 => Some((old - 1, new - 1)),
                Some(b'\\') => Some((old, new)), // No newline at end of file.
                _ => None,
            }
            .filter(|&(old, new)| old != 0 || new != 0);
        }
    }

    AcceptedLineCounts {
        accepted_added_lines,
        accepted_deleted_lines,
    }
}

fn unified_diff_hunk_lengths(header: &str) -> Option<(u64, u64)> {
    let mut ranges = header.split_ascii_whitespace();
    let old = unified_diff_range_length(ranges.next()?.strip_prefix('-')?)?;
    let new = unified_diff_range_length(ranges.next()?.strip_prefix('+')?)?;
    (ranges.next()? == "@@" && (old != 0 || new != 0)).then_some((old, new))
}

fn unified_diff_range_length(range: &str) -> Option<u64> {
    let (start, length) = range.split_once(',').unwrap_or((range, "1"));
    start.parse::<u64>().ok()?;
    length.parse().ok()
}

pub fn fingerprint_hash(domain: &str, value: &str) -> String {
    let mut hasher = sha1::Sha1::new();
    hasher.update(b"file-line-v1\0");
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    hasher.update(value.as_bytes());
    hex::encode(hasher.finalize())
}

pub(crate) fn accepted_line_fingerprint_event_request(
    input: AcceptedLineFingerprintEventInput,
) -> TrackEventRequest {
    let AcceptedLineFingerprintEventInput {
        event_type,
        turn_id,
        thread_id,
        product_surface,
        model_slug,
        completed_at,
        repo_hash,
        accepted_added_lines,
        accepted_deleted_lines,
    } = input;

    TrackEventRequest::AcceptedLineFingerprints(Box::new(
        CodexAcceptedLineFingerprintsEventRequest {
            event_type: "codex_accepted_line_fingerprints",
            event_params: CodexAcceptedLineFingerprintsEventParams {
                event_type,
                turn_id,
                thread_id,
                product_surface,
                model_slug,
                completed_at,
                repo_hash,
                accepted_added_lines,
                accepted_deleted_lines,
                line_fingerprints: Vec::new(),
            },
        },
    ))
}

pub async fn accepted_line_repo_hash_for_cwd(cwd: &Path) -> Option<String> {
    let remotes = get_git_remote_urls_assume_git_repo(cwd).await?;
    remotes
        .get("origin")
        .or_else(|| remotes.values().next())
        .map(|remote_url| {
            let canonical_remote_url =
                canonicalize_git_remote_url(remote_url).unwrap_or_else(|| remote_url.to_string());
            fingerprint_hash("repo", &canonical_remote_url)
        })
}


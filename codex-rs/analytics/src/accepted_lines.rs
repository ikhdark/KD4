//! The accepted-line event with its hashed repository identity.

mod diff_line_counts;

use crate::events::CodexAcceptedLineFingerprintsEventParams;
use crate::events::CodexAcceptedLineFingerprintsEventRequest;
use crate::events::TrackEventRequest;
use codex_git_utils::canonicalize_git_remote_url;
use codex_git_utils::get_git_remote_urls_assume_git_repo;
use sha1::Digest;
use std::path::Path;
pub(crate) use diff_line_counts::AcceptedLineCounts;
pub(crate) use diff_line_counts::accepted_line_counts_from_unified_diff;

fn repo_url_hash(url: &str) -> String {
    let mut hasher = sha1::Sha1::new();
    hasher.update(b"file-line-v1\0repo\0");
    hasher.update(url.as_bytes());
    hex::encode(hasher.finalize())
}

pub(crate) fn accepted_line_fingerprint_event_request(
    event_params: CodexAcceptedLineFingerprintsEventParams,
) -> TrackEventRequest {
    TrackEventRequest::AcceptedLineFingerprints(Box::new(
        CodexAcceptedLineFingerprintsEventRequest {
            event_type: "codex_accepted_line_fingerprints",
            event_params,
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
            repo_url_hash(&canonical_remote_url)
        })
}

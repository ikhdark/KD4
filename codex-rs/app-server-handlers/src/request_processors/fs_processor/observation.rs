//! Owns the content-free diagnostic record of a file RPC.

use std::io;

use super::FsRequestProcessor;
use crate::outgoing_message::LOCAL_OPERATION_PREFIX;

impl FsRequestProcessor {
    // Fingerprint the exact input without recording private paths or other names.
    // Comparing ingress and decoded facts also exposes Windows path rewriting.
    pub(crate) fn directory_path_facts(path: Option<&str>) -> serde_json::Value {
        use sha2::Digest;

        let syntax = path.map(|path| {
            let bytes = path.as_bytes();
            if path.starts_with("\\\\?\\") || path.starts_with("//?/") {
                "windows_verbatim"
            } else if path.starts_with("file:") {
                "file_uri"
            } else if bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes.get(1) == Some(&b':')
            {
                "windows_drive"
            } else if path.starts_with("\\\\") || path.starts_with("//") {
                "unc"
            } else if path.starts_with('/') {
                "unix_absolute"
            } else {
                "relative_or_other"
            }
        });
        serde_json::json!({"is_string":path.is_some(), "syntax":syntax,
            "bytes":path.map(str::len),
            "sha256":path.map(|path| hex::encode(sha2::Sha256::digest(path.as_bytes())))})
    }

    pub(crate) fn file_path_facts(path: Option<&str>) -> serde_json::Value {
        let mut facts = Self::directory_path_facts(path);
        // The refused-file diagnostic needs only separator layout and character
        // classes. Never copy other punctuation or control characters from a name.
        let shape = path
            .filter(|path| !std::path::Path::new(path).is_absolute())
            .map(|path| {
                path.chars()
                    .take(512)
                    .map(|character| match character {
                        '/' => '/',
                        '\\' => '\\',
                        character if character.is_ascii_alphabetic() => 'a',
                        character if character.is_ascii_digit() => '9',
                        character if character.is_ascii() => '?',
                        _ => 'u',
                    })
                    .collect::<String>()
            });
        facts["refused_shape"] = serde_json::json!(shape);
        facts
    }
}

// Correlate only opaque request occurrences; never journal paths, revisions,
// file contents or io::Error messages (which may contain all of those).
pub(super) fn fs_observation(operation: Option<&str>, method: &str) -> Option<codex_protocol::timing::observations::Span> {
    operation.map(|operation| codex_protocol::timing::observations::Span::start(
        if operation.starts_with(LOCAL_OPERATION_PREFIX) { "local_file_read" } else { "mobile_file_read" },
        "", "", operation, serde_json::json!({"method":method})))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FsOutcome {
    InvalidSizeLimit,
    SizeLimitOrChangedDuringRead,
    Read,
    RangeLimit,
    MetadataRead,
    DirectoryPageRead,
    ResponseBudgetExceeded,
    DirectoryRead,
    IoError,
}

impl FsOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidSizeLimit => "invalid_size_limit",
            Self::SizeLimitOrChangedDuringRead => "size_limit_or_changed_during_read",
            Self::Read => "read",
            Self::RangeLimit => "range_limit",
            Self::MetadataRead => "metadata_read",
            Self::DirectoryPageRead => "directory_page_read",
            Self::ResponseBudgetExceeded => "response_budget_exceeded",
            Self::DirectoryRead => "directory_read",
            Self::IoError => "io_error",
        }
    }
}

pub(super) fn finish_fs_observation(
    observation: &mut Option<codex_protocol::timing::observations::Span>,
    outcome: FsOutcome,
    facts: impl FnOnce() -> serde_json::Value,
) {
    if let Some(observation) = observation.take() {
        observation.finish(outcome.as_str(), facts());
    }
}

pub(super) fn observe_fs_error(observation: &mut Option<codex_protocol::timing::observations::Span>, error: &io::Error) {
    finish_fs_observation(observation, FsOutcome::IoError, || serde_json::json!({
        "io_error_kind":format!("{:?}", error.kind()), "os_error_code":error.raw_os_error()}));
}

//! Content-free evidence about the first broken record of an observed rollout.

use std::io;

use serde::Deserialize;
use serde::Serialize;

// Never put an unchecked string from a record, error or persisted notice into
// a diagnostic. The digest is the only variable-width wire value we accept.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct Digest(pub(crate) [u8; 32]);

impl TryFrom<String> for Digest {
    type Error = hex::FromHexError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let mut digest = [0; 32];
        hex::decode_to_slice(value, &mut digest)?;
        Ok(Self(digest))
    }
}

impl From<Digest> for String {
    fn from(value: Digest) -> String {
        hex::encode(value.0)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reference {
    sha256: Option<Digest>,
    expected_bytes: Option<u64>,
    diagnostic_replay: bool,
}

impl Reference {
    pub(crate) fn from_line(line: &str) -> Option<Self> {
        if !crate::payload_artifact::may_be_reference(line) {
            return None;
        }
        let record: serde_json::Value = serde_json::from_str(line).ok()?;
        (record["type"] == crate::payload_artifact::KIND).then(|| Self::from_payload(&record["payload"]))
    }

    pub(crate) fn from_payload(payload: &serde_json::Value) -> Self {
        Self {
            sha256: payload["sha256"].as_str().and_then(|hash| hash.to_owned().try_into().ok()),
            expected_bytes: payload["bytes"].as_u64(),
            diagnostic_replay: payload["item_type"] == "context_replay",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Cause {
    #[error("malformed rollout record")]
    MalformedRecord,
    #[error("invalid rollout payload reference")]
    InvalidReference,
    #[error("missing rollout payload")]
    Missing,
    #[error("rollout payload access denied")]
    AccessDenied,
    #[error("transient rollout payload I/O failure")]
    TransientIo,
    #[error("rollout payload I/O failure")]
    PayloadIo,
    #[error("rollout payload is not a regular file")]
    NotRegularFile,
    #[error("rollout payload length mismatch")]
    LengthMismatch,
    #[error("rollout payload checksum mismatch")]
    ChecksumMismatch,
    #[error("malformed rollout payload")]
    MalformedPayload,
    #[error("rollout payload type mismatch")]
    TypeMismatch,
    #[error("unsupported rollout representation")]
    UnsupportedRepresentation,
    #[error("invalid compaction checkpoint")]
    InvalidCheckpoint,
    #[error("invalid rollout settings")]
    InvalidSettings,
    #[error("invalid rollout format version")]
    InvalidVersion,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, thiserror::Error)]
#[error("{cause}")]
#[serde(deny_unknown_fields)]
pub(crate) struct Failure {
    pub(crate) cause: Cause,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunk_sha256: Option<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chunk_expected_bytes: Option<u64>,
}

impl From<Cause> for Failure {
    fn from(cause: Cause) -> Self {
        Self { cause, chunk_sha256: None, chunk_expected_bytes: None }
    }
}

impl Failure {
    pub(crate) fn chunk_hash(&self) -> Option<String> {
        self.chunk_sha256.map(String::from)
    }

    pub(crate) fn from_io(error: &io::Error) -> Self {
        if let Some(inner) = error.get_ref() {
            if let Some(failure) = inner.downcast_ref::<Self>() {
                return *failure;
            }
            if let Some(cause) = inner.downcast_ref::<Cause>() {
                return (*cause).into();
            }
        }
        use io::ErrorKind;
        match error.kind() {
            ErrorKind::NotFound => Cause::Missing,
            // Windows sharing and lock violations can both present as access errors.
            _ if matches!(error.raw_os_error(), Some(32 | 33)) => Cause::TransientIo,
            ErrorKind::PermissionDenied => Cause::AccessDenied,
            ErrorKind::WouldBlock | ErrorKind::Interrupted | ErrorKind::TimedOut => Cause::TransientIo,
            ErrorKind::InvalidData | ErrorKind::UnexpectedEof | ErrorKind::Other
                if error.raw_os_error().is_none() => Cause::MalformedPayload,
            _ => Cause::PayloadIo,
        }.into()
    }

    pub(crate) fn in_chunk(error: io::Error, hash: &str, bytes: u64) -> io::Error {
        let mut failure = Self::from_io(&error);
        failure.chunk_sha256 = hash.to_owned().try_into().ok();
        failure.chunk_expected_bytes = Some(bytes);
        io::Error::new(error.kind(), failure)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryGap {
    // One-based nonempty record ordinal. Includes intentionally skipped replay
    // references; unlike a projected item index, it survives failed hydration.
    pub(crate) record: usize,
    pub(crate) reference: Option<Reference>,
    pub(crate) failure: Failure,
    // Same normalized index stream as the diagnostic receipt, before hydration.
    // A hard refusal can only name the prefix actually read.
    pub(crate) source_revision: Digest,
    pub(crate) index_records_read: u64,
}

impl std::fmt::Display for HistoryGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| std::fmt::Error)?)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Integrity {
    pub(crate) parse_errors: usize,
    pub(crate) unresolved_payloads: usize,
    pub(crate) first_gap: Option<HistoryGap>,
}

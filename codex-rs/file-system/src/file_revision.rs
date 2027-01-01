//! Owns the results that tie file bytes to the exact revision they were read from.

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRangeRead {
    pub bytes: Vec<u8>,
    pub file_bytes: u64,
    /// Weak opened-object identity and metadata revision. Equal tokens do not
    /// establish that the bytes from different reads came from one version.
    pub revision: String,
}

/// Why a range read delivered nothing: the source is not the one it started
/// from. It is the payload of the `io::Error`, so a caller can tell a file that
/// is being written from a file that cannot be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileRangeChanged {
    /// The opened file no longer has the revision the caller expected.
    BetweenPages,
    /// The file changed while this range was read.
    DuringPage,
}

impl FileRangeChanged {
    pub fn is_cause_of(error: &std::io::Error) -> bool {
        error.get_ref().is_some_and(|source| source.is::<Self>())
    }
}

impl std::fmt::Display for FileRangeChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BetweenPages => "file revision changed between byte-range pages; discard the old continuation and start a new read",
            Self::DuringPage => "file changed during byte-range acquisition",
        })
    }
}

impl std::error::Error for FileRangeChanged {}

/// SHA-256 of the bytes observed from one opened regular file; no bytes are
/// retained. With concurrent writers, this is not a point-in-time snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileDigest {
    /// Lowercase hexadecimal SHA-256.
    pub sha256: String,
    pub file_bytes: u64,
    /// The same opaque opened-object revision as [`FileRangeRead::revision`].
    pub revision: String,
}

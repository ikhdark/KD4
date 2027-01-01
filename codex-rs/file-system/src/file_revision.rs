//! Owns the results that tie file bytes to the exact revision they were read from, and the form of its token.

use std::fmt;

use crate::NativeFileIdentity;

/// One opened file object and its metadata, behind the opaque revision token.
pub struct FileRevision {
    pub identity: NativeFileIdentity,
    pub length: u64,
    pub created: u64,
    pub written: u64,
    pub changed: i64,
    pub attributes: u32,
}

impl fmt::Display for FileRevision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "v2:{:x}:{:032x}:{:x}:{:x}:{:x}:{:x}:{:x}",
            self.identity.volume_serial_number,
            u128::from_be_bytes(self.identity.file_id),
            self.length,
            self.created,
            self.written,
            self.changed,
            self.attributes
        )
    }
}

impl FileRevision {
    /// Whether two tokens name the same file object by volume, file ID and creation time, whatever
    /// its length and times are now. Says nothing about content. False for a token of another form.
    pub fn same_file(left: &str, right: &str) -> bool {
        fn object(token: &str) -> Option<[&str; 3]> {
            let fields = token.strip_prefix("v2:")?.split(':').collect::<Vec<_>>();
            let &[volume, id, _length, created, _written, _changed, _attributes] = fields.as_slice() else {
                return None;
            };
            Some([volume, id, created])
        }
        object(left).is_some_and(|left| Some(left) == object(right))
    }
}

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
        error.get_ref().is_some_and(<dyn std::error::Error + Send + Sync>::is::<Self>)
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

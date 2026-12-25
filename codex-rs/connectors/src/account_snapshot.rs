//! Owns the last answer of a ChatGPT endpoint on disk: one size-bounded, schema-checked file per account.

use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_utils_string::sha1_hex;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::bounded_json;

/// The account whose answers may be shown together. Two scopes never share an answer.
///
/// The names and the order of the fields are part of the stored file names.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct ChatgptAccountScope {
    pub chatgpt_base_url: String,
    pub account_id: Option<String>,
    pub chatgpt_user_id: Option<String>,
    pub is_workspace_account: bool,
}

/// How a scope becomes a file name. No account identifier is written to disk.
pub enum SnapshotFileName {
    Fnv64,
    Sha1,
}

impl SnapshotFileName {
    fn hash(&self, scope: &ChatgptAccountScope) -> String {
        let scope = serde_json::to_vec(scope)
            .unwrap_or_else(|err| unreachable!("an account scope is plain JSON: {err}"));
        match self {
            Self::Fnv64 => {
                let mut hash = 0xcbf29ce484222325_u64;
                for byte in scope {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x100000001b3);
                }
                format!("{hash:016x}")
            }
            Self::Sha1 => sha1_hex(scope),
        }
    }
}

/// The parsed file of one snapshot kind.
pub trait SnapshotContents: DeserializeOwned {
    fn schema_version(&self) -> u8;
}

pub enum SnapshotReadError {
    Read(io::Error),
    Parse(serde_json::Error),
}

pub struct AccountSnapshotKind {
    /// Relative to the Codex home.
    pub directory: &'static str,
    pub schema_version: u8,
    pub file_name: SnapshotFileName,
    /// What the file is called when it exceeds the size limit.
    pub label: &'static str,
}

impl AccountSnapshotKind {
    pub fn path(&self, codex_home: &Path, scope: &ChatgptAccountScope) -> PathBuf {
        codex_home
            .join(self.directory)
            .join(format!("{}.json", self.file_name.hash(scope)))
    }

    /// `None` when there is no file or another build wrote it with another schema.
    pub fn read<T: SnapshotContents>(&self, path: &Path) -> Result<Option<T>, SnapshotReadError> {
        let bytes = match bounded_json::read(path, self.label) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(SnapshotReadError::Read(err)),
        };
        let contents: T = serde_json::from_slice(&bytes).map_err(SnapshotReadError::Parse)?;
        Ok((contents.schema_version() == self.schema_version).then_some(contents))
    }

    pub fn write(&self, path: &Path, contents: &impl Serialize) -> io::Result<()> {
        bounded_json::write(path, self.label, contents, /*pretty*/ false)
    }
}

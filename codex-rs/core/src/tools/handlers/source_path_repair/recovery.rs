//! Private custody of the terminal native mutation before rollout projection.
//! An intent or a current filesystem snapshot can never mint this receipt.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Hash, Intent, MAX_RECORD_BYTES, Record};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    thread: String,
    id: Uuid,
    intent: Hash,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    binding: Binding,
    settlement: Record,
}

#[derive(Clone)]
pub(super) struct Custody {
    path: PathBuf,
    binding: Binding,
    revision: Hash,
}

impl Custody {
    pub(super) fn new(home: &Path, thread: String, id: Uuid, intent: &Intent) -> io::Result<Self> {
        let binding = Binding {
            thread,
            id,
            intent: Sha256::digest(serde_json::to_vec(intent).map_err(io::Error::other)?).into(),
        };
        let key = hex::encode(Sha256::digest(
            serde_json::to_vec(&binding).map_err(io::Error::other)?,
        ));
        Ok(Self {
            path: home.join("managed-patch-custody-v1").join(format!("{key}.receipt")),
            binding,
            revision: intent.revision,
        })
    }

    fn valid_settlement(&self, record: &Record) -> bool {
        match record {
            Record::NoEffect { id, revision } | Record::Unresolved { id, revision, .. } => {
                *id == self.binding.id && *revision == self.revision
            }
            Record::Proof { id, proof } => *id == self.binding.id && proof.revision == self.revision,
            _ => false,
        }
    }

    fn encode(&self, record: Record) -> io::Result<Vec<u8>> {
        if !self.valid_settlement(&record) {
            return Err(invalid());
        }
        let mut bytes = serde_json::to_vec(&Envelope {
            version: 1,
            binding: self.binding.clone(),
            settlement: record,
        })
        .map_err(io::Error::other)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(io::Error::other("managed patch custody exceeds its bound"));
        }
        let seal = Sha256::digest(&bytes);
        bytes.extend_from_slice(&seal);
        Ok(bytes)
    }

    fn read_bytes(&self) -> io::Result<Option<Vec<u8>>> {
        let parent = self.path.parent().expect("private custody directory");
        match fs::symlink_metadata(parent) {
            Ok(metadata) if !metadata.is_dir() || super::is_windows_reparse(&metadata) => return Err(invalid()),
            Ok(_) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let file = match open_receipt(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || super::is_windows_reparse(&metadata) {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take((MAX_RECORD_BYTES + 33) as u64).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    pub(super) fn load(&self) -> io::Result<Option<Record>> {
        self.read_bytes()?.map(|bytes| self.decode(&bytes)).transpose()
    }

    fn decode(&self, bytes: &[u8]) -> io::Result<Record> {
        if !valid_receipt_length(bytes) {
            return Err(invalid());
        }
        let (body, seal) = bytes.split_at(bytes.len() - 32);
        if &Sha256::digest(body)[..] != seal {
            return Err(invalid());
        }
        let envelope: Envelope = serde_json::from_slice(body).map_err(|_| invalid())?;
        if envelope.version != 1
            || envelope.binding != self.binding
            || !self.valid_settlement(&envelope.settlement)
        {
            return Err(invalid());
        }
        Ok(envelope.settlement)
    }

    pub(super) fn publish(&self, record: Record) -> io::Result<()> {
        let bytes = self.encode(record)?;
        let parent = self.path.parent().expect("private custody directory");
        fs::create_dir_all(parent)?;
        if super::is_windows_reparse(&fs::symlink_metadata(parent)?) {
            return Err(invalid());
        }
        if let Some(existing) = self.read_bytes()? {
            return if existing == bytes { Ok(()) } else { Err(invalid()) };
        }
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(&bytes)?;
        staged.as_file().sync_all()?;
        let (file, path) = staged.keep().map_err(|error| error.error)?;
        let mut staged = tempfile::TempPath::try_from_path(path)?;
        drop(file);
        match publish(&staged, &self.path) {
            Ok(()) => {
                staged.disable_cleanup(true);
                Ok(())
            }
            Err(error) => match self.read_bytes()? {
                Some(existing) if existing == bytes => Ok(()),
                Some(_) => Err(invalid()),
                None => Err(error),
            },
        }
    }

    // Only called after the same record is durably projected into the rollout.
    pub(super) fn retire(&self, record: Record) -> io::Result<()> {
        let bytes = self.encode(record)?;
        if let Some(existing) = self.read_bytes()? {
            if !valid_receipt_length(&existing) {
                return Err(invalid());
            }
            if existing == bytes {
                fs::remove_file(&self.path)?;
            }
        }
        Ok(())
    }
}

fn valid_receipt_length(bytes: &[u8]) -> bool {
    (33..=MAX_RECORD_BYTES + 32).contains(&bytes.len())
}

fn open_receipt(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "conflicting or malformed managed-patch custody")
}

#[cfg(windows)]
fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let parent = fs::canonicalize(destination.parent().expect("private custody directory"))?;
    let encode = |path: &Path| {
        parent
            .join(path.file_name().expect("private custody file"))
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let source = encode(source);
    let destination = encode(destination);
    // SAFETY: Paths are NUL-terminated UTF-16 buffers. Source and destination
    // are private names in the same directory; never replace an earlier receipt.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn publish(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "managed-patch custody is Windows-only"))
}

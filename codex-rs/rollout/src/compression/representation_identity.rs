//! Owns the proof that two rollout files are the same object or hold the same bytes.

use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_file_system::file_identity;

use super::path;

const CONFLICTING_REPRESENTATIONS: &str = "conflicting rollout representations; both copies retained";
const NOT_AN_ORDINARY_FILE: &str = "rollout identity requires an ordinary file";

/// Preflight is advisory; repeat under the physical lock before staging.
/// A hidden sibling is not automatically safe to retire.
pub fn rollout_files_for_deletion(plain: &Path) -> io::Result<Vec<PathBuf>> {
    let compressed = path::compressed_rollout_path(plain);
    let mut copies = Vec::new();
    for path in [plain, compressed.as_path()] {
        match open_rollout_duplicate(path) {
            Ok(file) => copies.push((path, file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    if let [(first, a), (second, b)] = copies.as_slice()
        && !rollouts_have_identical_bytes((first, a), (second, b))?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            CONFLICTING_REPRESENTATIONS,
        ));
    }
    for (path, file) in &copies {
        if !rollout_handles_same_identity(&open_rollout_duplicate(path)?, file)? {
            return Err(io::Error::other("rollout changed before deletion"));
        }
    }
    Ok(copies.into_iter().map(|(path, _)| path.to_owned()).collect())
}

// The append owner already holds the representation and byte-write locks.
// An interrupted cleanup can leave an identical pair. Never make an
// ambiguous pair diverge, and never discard bytes from a conflicting pair.
pub(super) fn reconcile_append_representations(plain: &Path, compressed: &Path) -> io::Result<()> {
    let compressed_file = match open_rollout_duplicate(compressed) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    let plain_file = open_rollout_duplicate(plain)?;
    if !rollouts_have_identical_bytes((plain, &plain_file), (compressed, &compressed_file))?
        || !rollout_handles_same_identity(&open_rollout_duplicate(plain)?, &plain_file)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            CONFLICTING_REPRESENTATIONS,
        ));
    }
    remove_owned_rollout_file(compressed, &compressed_file)
}

/// Open a rollout copy for a duplicate comparison without following a
/// substituted name: the descriptor is validated as an ordinary file, so it is
/// the object that gets read and the object a later removal is bound to.
pub(in crate::compression) fn open_rollout_duplicate(path: &Path) -> io::Result<File> {
    open_regular_identity_file(path).map_err(|error| {
        // The identity helper reports non-ordinary files without an OS error code.
        if error.raw_os_error().is_none() && error.kind() == io::ErrorKind::Other {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "rollout duplicate is not an ordinary file; preserving both copies",
            )
        } else {
            error
        }
    })
}

/// Compare the decoded bytes of two opened rollout copies from their current
/// offsets; the paths only select the plain or zstd decoding.
pub(in crate::compression) fn rollouts_have_identical_bytes(
    first: (&Path, &File),
    second: (&Path, &File),
) -> io::Result<bool> {
    use std::io::BufRead;
    fn reader<'a>((path, file): (&Path, &'a File)) -> io::Result<Box<dyn BufRead + 'a>> {
        if path.extension().is_some_and(|extension| extension == "zst") {
            Ok(Box::new(std::io::BufReader::new(
                zstd::stream::read::Decoder::new(file)?,
            )))
        } else {
            Ok(Box::new(std::io::BufReader::new(file)))
        }
    }
    readers_have_identical_bytes(reader(first)?, reader(second)?)
}

pub(in crate::compression) fn readers_have_identical_bytes(
    mut first: impl io::BufRead,
    mut second: impl io::BufRead,
) -> io::Result<bool> {
    loop {
        let a = first.fill_buf()?;
        let b = second.fill_buf()?;
        if a.is_empty() || b.is_empty() {
            return Ok(a.is_empty() && b.is_empty());
        }
        let count = a.len().min(b.len());
        if a[..count] != b[..count] {
            return Ok(false);
        }
        first.consume(count);
        second.consume(count);
    }
}

/// Open only a regular, non-indirect identity file for storage maintenance.
pub fn open_regular_rollout_identity_file(path: &Path) -> io::Result<File> {
    open_regular_identity_file(path)
}

/// Identity, not equal content, makes an interrupted hard-link restore safe.
pub fn rollout_files_same_identity(first: &Path, second: &Path) -> io::Result<bool> {
    let first = open_regular_identity_file(first)?;
    let second = open_regular_identity_file(second)?;
    rollout_handles_same_identity(&first, &second)
}

fn open_regular_identity_file(path: &Path) -> io::Result<File> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            NOT_AN_ORDINARY_FILE,
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    validate_regular_identity_file(&file)?;
    // Also reject a substituted symlink on platforms without a no-follow std open.
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "rollout identity path changed to a non-file",
        ));
    }
    Ok(file)
}

fn validate_regular_identity_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other(
                "rollout identity cannot follow a reparse point",
            ));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other(
            NOT_AN_ORDINARY_FILE,
        ));
    }
    Ok(())
}

pub(in crate::compression) fn rollout_handles_same_identity(first: &File, second: &File) -> io::Result<bool> {
    Ok(file_identity(first)? == file_identity(second)?)
}

/// Some filesystems report no file ID. Ask before publishing a second
/// representation: without an ID the first one could not be removed again.
pub(in crate::compression) fn require_rollout_identity(file: &File) -> io::Result<()> {
    file_identity(file).map(drop)
}

/// Settle only the object this compressor published, never a substituted name.
pub(in crate::compression) fn remove_owned_rollout_file(path: &Path, published: &File) -> io::Result<()> {
    #[cfg(windows)]
    let current = {
        use std::os::windows::fs::OpenOptionsExt;
        // Exclude rename/delete while checking and deleting this exact handle.
        std::fs::OpenOptions::new()
            .access_mode(0x0001_0080)
            .share_mode(0x0000_0003)
            .custom_flags(0x0020_0000)
            .open(path)
    };
    #[cfg(not(windows))]
    let current = open_regular_identity_file(path);
    let current = match current {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    validate_regular_identity_file(&current)?;
    if !rollout_handles_same_identity(&current, published)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "compressed rollout was replaced; replacement retained",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
        use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
        use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
        let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: current owns the delete-capable handle and disposition has
        // exactly the layout and size required by FileDispositionInfo.
        if unsafe {
            SetFileInformationByHandle(
                current.as_raw_handle() as _,
                FileDispositionInfo,
                (&disposition as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of_val(&disposition) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::fs::remove_file(path)
    }
}

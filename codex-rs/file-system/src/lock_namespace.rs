//! Account-wide admission files for native patch captures and endpoint leases.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::GENERIC_READ;

use crate::confined_file::open_pinned_regular_file;
use crate::directory_guard::create_pinned_new;
use crate::directory_guard::missing_guarded_root;

const PROFILE_UNAVAILABLE: &str = "patch admission requires the Windows account profile";
const INVALID_LOCK_KEY: &str = "patch lock key must be hexadecimal";

fn lock_directory() -> io::Result<&'static File> {
    static DIRECTORY: OnceLock<File> = OnceLock::new();
    if let Some(directory) = DIRECTORY.get() {
        return Ok(directory);
    }
    // FOLDERID_Profile is account-bound. Even FOLDERID_LocalAppData can expand
    // a process-specific USERPROFILE. Never fall back to TEMP or CODEX_HOME.
    let profile = dirs::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other(PROFILE_UNAVAILABLE))?;
    let path = std::fs::canonicalize(profile)?.join(".codex-patch-locks-v1");
    if !path.try_exists()? {
        std::fs::create_dir_all(&path)?;
    }
    // Refuse a redirected lock directory. Keep its handle pinned so each
    // open uses the same object, not a fresh traversal of a mutable path.
    let directory = crate::lock_directory_chain(&path)?.pop().ok_or_else(missing_guarded_root)?;
    Ok(DIRECTORY.get_or_init(|| directory))
}

/// Capture buckets (three hex digits) and endpoint SHA-256 digests (64)
/// have disjoint names. Never unlink an admission file: a waiter must
/// acquire the same object as an existing owner.
pub fn open_patch_lock(key: &str) -> io::Result<File> {
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, INVALID_LOCK_KEY));
    }
    let directory = lock_directory()?;
    let name = OsString::from(format!("{key}.lock"));
    // LockFileEx accepts a read-only handle even for exclusive locks. Open
    // existing files read-only and deny deletion, including after a race.
    let existing = || {
        open_pinned_regular_file(directory, &name, Path::new(&name)).map(|(file, _)| file)
    };
    match existing() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => return result,
    }
    match create_pinned_new(directory, &name, GENERIC_READ) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => existing(),
        result => result,
    }
}

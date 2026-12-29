//! Windows-owned execution copies for approved plugin hook sources.
use std::fs;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use codex_utils_absolute_path::AbsolutePathBuf;
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_READ, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, WRITE_DAC,
};

// Owner Rights limits access to the staging area's existing owner without
// exposing plugin bytes to other local users. The final ACL grants neither
// file writes nor WRITE_DAC to subsequent opens. Only the private descriptor
// retained before sealing can restore access for cleanup.
const OWNER_BUILD: &str = "D:P(A;OICI;FA;;;OW)";
const OWNER_READ_EXECUTE: &str = "D:P(A;;GRGX;;;OW)";

#[derive(Debug)]
pub(in crate::engine) struct PluginSnapshot {
    root: AbsolutePathBuf,
    temp: tempfile::TempDir,
    root_pin: Option<fs::File>,
    sealed: Vec<(PathBuf, fs::File)>,
}

impl PluginSnapshot {
    pub(in crate::engine) fn stage(
        source: &AbsolutePathBuf,
        cancelled: &dyn Fn() -> bool,
    ) -> io::Result<(Self, String)> {
        super::ensure_active(cancelled)?;
        let temp = tempfile::Builder::new().prefix("codex-plugin-version-").tempdir()?;
        let root = AbsolutePathBuf::from_absolute_path(temp.path())
            .map_err(io::Error::other)?;
        let mut snapshot = Self { root, temp, root_pin: None, sealed: Vec::new() };
        let root_pin = open_for_sealing(snapshot.temp.path())?;
        set_owner_dacl(&root_pin, OWNER_BUILD)?;
        snapshot.root_pin = Some(root_pin);

        super::fingerprint::copy_bundle(source, snapshot.root.as_path(), cancelled)?;
        // Open every entry before sealing the first one: sealing a directory
        // takes the inherited access from its children, and only a handle from
        // before that can seal and later release them. An open entry cannot be
        // written, renamed or deleted.
        let mut pending = vec![snapshot.root.to_path_buf()];
        while let Some(path) = pending.pop() {
            super::ensure_active(cancelled)?;
            let pin = if path == snapshot.root.as_path() {
                snapshot.root_pin.take().unwrap_or_else(|| unreachable!("unsealed snapshot root"))
            } else {
                open_for_sealing(&path)?
            };
            let is_directory = pin.metadata()?.is_dir();
            snapshot.sealed.push((path.clone(), pin));
            if is_directory {
                for entry in fs::read_dir(path)? {
                    super::ensure_active(cancelled)?;
                    pending.push(entry?.path());
                }
            }
        }
        for (_, pin) in &snapshot.sealed {
            set_owner_dacl(pin, OWNER_READ_EXECUTE)?;
        }

        // Taken from the sealed copy: an entry added in between is not approved.
        let digest = super::fingerprint::plugin_content_hash(&snapshot.root, cancelled)?;
        Ok((snapshot, digest))
    }

    pub(in crate::engine) fn root(&self) -> &AbsolutePathBuf {
        &self.root
    }
}

impl Drop for PluginSnapshot {
    fn drop(&mut self) {
        // Only owned temporary entries that this object actually sealed are
        // reopened for removal, before TempDir releases the directory.
        for (path, pin) in self.sealed.drain(..) {
            if let Err(error) = set_owner_dacl(&pin, OWNER_BUILD) {
                tracing::warn!(target: "codex_hooks::engine::plugin_snapshot", %error, path = %path.display(), "could not restore owned plugin snapshot access");
            }
        }
        drop(self.root_pin.take());
    }
}

fn open_for_sealing(path: &Path) -> io::Result<fs::File> {
    let pin = fs::OpenOptions::new()
        .access_mode(GENERIC_READ | WRITE_DAC)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = pin.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!metadata.is_file() && !metadata.is_dir())
    {
        return Err(io::Error::other("plugin execution copy contains an indirect or unsupported entry"));
    }
    Ok(pin)
}

fn set_owner_dacl(file: &fs::File, sddl: &str) -> io::Result<()> {
    let sddl_wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: the input is NUL-terminated and the descriptor output points to
    // a writable pointer. Windows owns the initial allocation.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(), 1, &mut descriptor, std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl = std::ptr::null_mut();
    // SAFETY: the initialized descriptor stays live through SetSecurityInfo.
    // The other arguments point to correctly typed, writable outputs.
    let result = if unsafe {
        GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
    } == 0
    {
        Err(io::Error::last_os_error())
    } else if present == 0 || dacl.is_null() {
        Err(io::Error::other("plugin snapshot access list is missing"))
    } else {
        // SAFETY: the handle owns WRITE_DAC, and the supplied ACL resides
        // inside the still-live descriptor. No owner or SACL change is made.
        let code = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
    };
    // SAFETY: the successful conversion allocated this descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    result
}

//! Best-effort source identity for installed plugins used by hook trust.
//!
//! Hash bundle files, excluding generated Python bytecode, virtual environments,
//! and package metadata. This detects source changes, not tampering inside those
//! runtime artifacts. Cancellation is checked between entries and bounded reads.
//! Ported from upstream 2bf2bdf82c ("Bind plugin hook approval to plugin contents").

use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::Digest;
use sha2::Sha256;

pub(in crate::engine) fn plugin_content_hash(
    root: &AbsolutePathBuf,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<String> {
    walk_bundle(root, None, cancelled)?
        .ok_or_else(|| io::Error::other("plugin digest was unavailable"))
}

/// Stage bytes before fingerprinting the read-only copy itself.
#[cfg(windows)]
pub(in crate::engine) fn copy_bundle(
    root: &AbsolutePathBuf,
    destination: &Path,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    walk_bundle(root, Some(destination), cancelled).map(|_| ())
}

fn walk_bundle(
    root: &AbsolutePathBuf,
    destination: Option<&Path>,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Option<String>> {
    let check_cancelled = || {
        if cancelled() {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    let root = root.as_path();
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::other("plugin root is not a directory"));
    }
    let mut pending = vec![root.to_path_buf()];
    let mut hash = destination.is_none().then(|| {
        let mut hash = Sha256::new();
        hash.update(b"codex-plugin-bundle-v1");
        hash
    });
    let mut buffer = [0_u8; 64 * 1024];
    while let Some(path) = pending.pop() {
        check_cancelled()?;
        let relative_path = path.strip_prefix(root).map_err(io::Error::other)?;
        if relative_path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| {
                matches!(name, "__pycache__" | ".venv")
                    || name.ends_with(".pyc")
                    || name.ends_with(".egg-info")
            })
        {
            continue;
        }
        let name = relative_path.as_os_str().as_encoded_bytes();
        if let Some(hash) = &mut hash {
            hash.update((name.len() as u64).to_le_bytes());
            hash.update(name);
        }
        let metadata = fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other(format!(
                    "plugin bundle contains a reparse point: {}",
                    path.display()
                )));
            }
        }
        let target = destination
            .filter(|_| !relative_path.as_os_str().is_empty())
            .map(|root| root.join(relative_path));
        if metadata.is_dir() {
            if let Some(target) = target {
                fs::create_dir(target)?;
            }
            if let Some(hash) = &mut hash {
                hash.update(b"directory");
            }
            let mut entries = Vec::new();
            for entry in fs::read_dir(&path)? {
                check_cancelled()?;
                entries.push(entry?);
            }
            entries.sort_by_key(fs::DirEntry::file_name);
            pending.extend(entries.iter().rev().map(fs::DirEntry::path));
        } else if metadata.is_file() {
            check_cancelled()?;
            let mut open_source = fs::OpenOptions::new();
            open_source.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
                };
                open_source.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).share_mode(FILE_SHARE_READ);
            }
            let source = open_source.open(&path)?;
            let opened = source.metadata()?;
            if !opened.is_file() {
                return Err(io::Error::other("plugin entry changed while opening"));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
                if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::Error::other("plugin entry changed into a reparse point"));
                }
            }
            let length = opened.len();
            if let Some(hash) = &mut hash {
                hash.update(b"file");
                hash.update(length.to_le_bytes());
            }
            let mut output = target.map(fs::File::create_new).transpose()?;
            // Bound each read to the actual open source, detecting growth or
            // truncation instead of accepting a partial fingerprint.
            let mut file = source.take(length.saturating_add(1));
            let mut bytes_read = 0_u64;
            loop {
                check_cancelled()?;
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                bytes_read += count as u64;
                if let Some(hash) = &mut hash {
                    hash.update(&buffer[..count]);
                }
                if let Some(output) = &mut output {
                    output.write_all(&buffer[..count])?;
                }
            }
            if bytes_read != length {
                return Err(io::Error::other("plugin file changed while fingerprinting"));
            }
        } else {
            return Err(io::Error::other(format!(
                "unsupported plugin entry type: {}",
                path.display()
            )));
        }
    }
    check_cancelled()?;
    Ok(hash.map(|hash| format!("sha256:{}", lower_hex(&hash.finalize()))))
}

pub(in crate::engine) fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

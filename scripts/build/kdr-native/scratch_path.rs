//! Shared checkout scratch admission for the native binary and its Windows bootstrap.

use std::{
    fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub(crate) fn directory(root: &Path, owner: &Path) -> io::Result<PathBuf> {
    let local = owner.join(".local");
    if owner != root && fs::canonicalize(root.join(".local"))? != fs::canonicalize(&local)? {
        return Err(io::Error::other(
            "KDR workspace does not link to the canonical local store",
        ));
    }
    let mut path = owner.to_path_buf();
    for part in [".local", "scratch"] {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other(format!(
                "expected an ordinary KDR scratch directory: {}",
                path.display()
            )));
        }
    }
    Ok(path)
}

//! Owns hashing one ordinary file without racing a change.

use std::fs;
use std::io::Read;
use std::path::Path;

use sha2::Digest;
use sha2::Sha256;

use super::Hash;
use super::PER_FILE_LIMIT;
use super::case_keys::valid_path;
use super::filesystem::guarded_metadata;
use super::filesystem::read;
use super::filesystem::reparse;
use super::hash;
use super::notes::Notes;

pub(in crate::tools::source_path_repair) fn diagnostic_read(root: &Path, path: &str, mut limit: usize) -> Option<Vec<u8>> {
    if !valid_path(path) {
        return None;
    }
    read(root, path, &mut limit, PER_FILE_LIMIT, &mut Notes::default())
}

pub(in crate::tools::source_path_repair) fn diagnostic_hash(root: &Path, path: &str) -> Option<Hash> {
    diagnostic_read(root, path, PER_FILE_LIMIT).map(|bytes| hash(&bytes))
}

pub(in crate::tools::source_path_repair) const LARGE_JS_IMAGE_LIMIT: usize = 8 * 1024 * 1024;

pub(in crate::tools::source_path_repair) fn is_js_source(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        ["js", "mjs", "cjs"]
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    })
}

/// Authenticates an exact managed mutation image without materializing its
/// bytes or raising the per-file budget for inventory and diagnostic scans.
pub(in crate::tools::source_path_repair) fn endpoint_hash(root: &Path, path: &str) -> Option<Hash> {
    if !valid_path(path) {
        return None;
    }
    if !is_js_source(path) {
        return diagnostic_hash(root, path);
    }
    let (file, before) = codex_file_system::open_guarded_file_no_follow(&root.join(path)).ok()?;
    if before.len() > LARGE_JS_IMAGE_LIMIT as u64 {
        return None;
    }
    let digest = stable_open_file_hash(&file, &before, LARGE_JS_IMAGE_LIMIT as u64)?;
    // An endpoint must still be the same ordinary path, not just a stable handle.
    let current = guarded_metadata(root, path).ok()?;
    (current.is_file()
        && !reparse(&current)
        && before.len() == current.len()
        && before.modified().ok()? == current.modified().ok()?)
        .then_some(digest)
}

pub(in crate::tools::source_path_repair) fn diagnostic_program_hash(path: &Path) -> Option<Hash> {
    const MAX: u64 = 256 * 1024 * 1024;
    let (file, before) = codex_file_system::open_guarded_file_no_follow(path).ok()?;
    if before.len() > MAX {
        return None;
    }
    stable_open_file_hash(&file, &before, MAX)
}

// Both callers bound the preimage before hashing. Read one byte past the
// limit to reject growth, then compare against the opened file as well.
fn stable_open_file_hash(file: &fs::File, before: &fs::Metadata, limit: u64) -> Option<Hash> {
    let mut reader = file.take(limit + 1);
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut count = 0;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        count += read as u64;
        digest.update(&buffer[..read]);
    }
    let after = file.metadata().ok()?;
    (count == before.len() && count == after.len() && before.modified().ok()? == after.modified().ok()?)
        .then(|| digest.finalize().into())
}

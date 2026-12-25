//! Owns the assessment of a source_inspection criterion against the acquired file.

use std::io::Read;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

// Match the native producer's bound. Unknown, unreadable, changed and oversized
// targets fail closed; checking a hash never delivers source or acquires it.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

pub(super) async fn current_fingerprint(root: PathBuf, path: String) -> Option<(String, u64)> {
    tokio::task::spawn_blocking(move || {
        let root = std::fs::canonicalize(root).ok()?;
        let target = root.join(path);
        let canonical = std::fs::canonicalize(&target).ok()?;
        if !canonical.starts_with(&root) { return None; }
        let (mut file, before) = codex_file_system::open_confined_file_with_metadata(&root, &canonical).ok()?;
        if !before.is_file() || before.len() > MAX_SOURCE_BYTES { return None; }
        let file_id = codex_file_system::file_identity(&file).ok()?;
        let mut digest = Sha256::new();
        let mut bytes = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 { break; }
            bytes = bytes.checked_add(count as u64)?;
            if bytes > MAX_SOURCE_BYTES { return None; }
            digest.update(&buffer[..count]);
        }
        let after = file.metadata().ok()?;
        let (named_file, named) = codex_file_system::open_confined_file_with_metadata(&root, &target).ok()?;
        if codex_file_system::file_identity(&named_file).ok()? != file_id
            || bytes != before.len() || bytes != after.len()
            || before.modified().ok()? != after.modified().ok()?
            || named.len() != after.len() || named.modified().ok()? != after.modified().ok()?
            || std::fs::canonicalize(&target).ok()? != canonical
        {
            return None;
        }
        Some((hex::encode(digest.finalize()), bytes))
    }).await.ok().flatten()
}

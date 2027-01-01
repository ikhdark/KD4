//! Owns which files of a session can go back to the content with which a check passed, byte for byte.

use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use super::blocking;
use crate::FunctionCallError;
use crate::tool_history::sha256;
use crate::tools::check_history::Run;
use crate::tools::check_history::Suspect;
use crate::tools::check_history::Suspects;

/// Code Mode passes both versions of every file to the patch tool.
const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

/// Why a file stays as it is.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kept {
    /// Another session, a command or an editor also changed it after the pass.
    AlsoChangedByOthers,
    /// It is no longer what this session left.
    ChangedSince,
    /// The recorded hash matches no version of the stored content.
    OriginalNotExact,
    NotText,
    TooLarge,
}

enum Restored {
    Replace { sha256: String, current: String, original: String },
    Add { original: String },
    Remove { sha256: String },
    /// It already is what passed.
    Same,
}

pub(super) async fn read(run: &Run, suspects: Arc<Suspects>) -> Result<Value, FunctionCallError> {
    let root = run.launch.root.clone();
    blocking(move || {
        let (mut replace, mut add, mut remove, mut kept) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut left = MAX_TOTAL_BYTES;
        for file in suspects.files.iter().filter(|file| file.has_own_edit()) {
            let path = root.join(file.path.replace('/', "\\"));
            let size = |texts: &[&String]| texts.iter().map(|text| text.len()).sum::<usize>();
            match restored(&suspects, file, &path)? {
                Err(reason) => kept.push(json!({"path": file.path, "reason": reason})),
                Ok(Restored::Replace { current, original, .. }) if size(&[&current, &original]) > left =>
                    kept.push(json!({"path": file.path, "reason": Kept::TooLarge})),
                Ok(Restored::Replace { sha256, current, original }) => {
                    left -= size(&[&current, &original]);
                    replace.push(json!([path, sha256, current, original]));
                }
                Ok(Restored::Add { original }) if original.len() > left =>
                    kept.push(json!({"path": file.path, "reason": Kept::TooLarge})),
                Ok(Restored::Add { original }) => {
                    left -= original.len();
                    add.push(json!([path, original]));
                }
                Ok(Restored::Remove { sha256 }) => remove.push(json!([path, sha256])),
                Ok(Restored::Same) => {}
            }
        }
        Ok(json!({"replace": replace, "add": add, "remove": remove, "kept": kept}))
    }).await
}

fn restored(suspects: &Suspects, file: &Suspect, path: &Path) -> Result<Result<Restored, Kept>, String> {
    let Some((before, after)) = file.own_endpoints() else { return Ok(Err(Kept::AlsoChangedByOthers)) };
    let current = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", file.path)),
    };
    let current_hash = current.as_deref().map(sha256);
    if current_hash.as_deref() == before {
        return Ok(Ok(Restored::Same));
    }
    if current_hash.as_deref() != after {
        return Ok(Err(Kept::ChangedSince));
    }
    let original = match before {
        None => None,
        Some(hash) => {
            let stored = suspects.snapshots.file(&suspects.passed, &file.path)?;
            let Some(exact) = stored.and_then(|stored| exact(stored, hash)) else {
                return Ok(Err(Kept::OriginalNotExact));
            };
            let Ok(text) = String::from_utf8(exact) else { return Ok(Err(Kept::NotText)) };
            Some(text)
        }
    };
    Ok(match (current, original, current_hash) {
        (Some(_), None, Some(sha256)) => Ok(Restored::Remove { sha256 }),
        (Some(bytes), Some(original), Some(sha256)) => match String::from_utf8(bytes) {
            // The patch tool replaces text by text, so neither side can be empty.
            Ok(current) if !current.is_empty() && !original.is_empty() => Ok(Restored::Replace { sha256, current, original }),
            _ => Err(Kept::NotText),
        },
        (None, Some(original), _) => Ok(Restored::Add { original }),
        _ => Ok(Restored::Same),
    })
}

/// Git stores text without its line endings where the repository says so. The recorded hash is that of
/// the real file, so it tells which of them it had.
fn exact(stored: Vec<u8>, hash: &str) -> Option<Vec<u8>> {
    if sha256(&stored) == hash {
        return Some(stored);
    }
    let unix = without_carriage_returns(&stored);
    if sha256(&unix) == hash {
        return Some(unix);
    }
    let mut windows = Vec::with_capacity(unix.len() + unix.len() / 32);
    for byte in unix {
        if byte == b'\n' {
            windows.push(b'\r');
        }
        windows.push(byte);
    }
    (sha256(&windows) == hash).then_some(windows)
}

fn without_carriage_returns(bytes: &[u8]) -> Vec<u8> {
    let mut unix = Vec::with_capacity(bytes.len());
    for (index, &byte) in bytes.iter().enumerate() {
        if byte != b'\r' || bytes.get(index + 1) != Some(&b'\n') {
            unix.push(byte);
        }
    }
    unix
}

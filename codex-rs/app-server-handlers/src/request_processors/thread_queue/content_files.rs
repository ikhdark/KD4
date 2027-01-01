//! Owns queued input that is too large for the queue's database row: one file per
//! content, named by its hash, in a folder of the thread. Only the holder of the
//! queue lock writes or removes files. A file exists before a row refers to it.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use super::Queue;
use super::ThreadQueueRequestProcessor;
use super::model::QUEUE_CONTENT_FILE;
use super::queue_error;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::internal_error;
use serde_json::Value;
use sha2::Digest as _;
use sha2::Sha256;

/// Ordinary messages stay in the row. Images and attached files do not.
const INLINE_CONTENT_BYTES: usize = 256 * 1024;

fn content_path(directory: &Path, hash: &str) -> PathBuf {
    directory.join(format!("{hash}.json"))
}

impl ThreadQueueRequestProcessor {
    pub(super) fn content_directory(&self, id: ThreadId) -> PathBuf {
        self.codex_home.join("thread-queue-files").join(id.to_string())
    }
}

impl Queue {
    /// Moves every large content to its file, so that the row refers to it.
    pub(super) fn store_large_contents(&self, directory: &Path) -> Result<(), JSONRPCErrorError> {
        let store = |json: &str| -> Result<Option<String>, JSONRPCErrorError> {
            if json.len() <= INLINE_CONTENT_BYTES {
                return Ok(None);
            }
            let hash = hex::encode(Sha256::digest(json.as_bytes()));
            let path = content_path(directory, &hash);
            // The name states the content, so an existing file is already right.
            if !path.is_file() {
                std::fs::create_dir_all(directory).map_err(queue_error)?;
                codex_file_system::write_atomically(&path, json).map_err(queue_error)?;
            }
            Ok(Some(hash))
        };
        for submission in &self.submissions {
            submission.store_with(store)?;
        }
        for input in self.execution_inputs.values() {
            input.store_with(store)?;
        }
        Ok(())
    }

    /// Removes files that the committed queue no longer refers to.
    pub(super) fn remove_unused_contents(&self, directory: &Path) {
        let Ok(files) = std::fs::read_dir(directory) else { return };
        let used: HashSet<PathBuf> = self
            .submissions
            .iter()
            .filter_map(|submission| submission.file())
            .chain(self.execution_inputs.values().filter_map(|input| input.file()))
            .map(|hash| content_path(directory, hash))
            .collect();
        for file in files.flatten() {
            if !used.contains(&file.path())
                && let Err(error) = std::fs::remove_file(file.path())
            {
                tracing::debug!(target: super::QUEUE_LOG_TARGET, %error, "an unused queue file remains until the next change");
            }
        }
        if used.is_empty() {
            let _ = std::fs::remove_dir(directory);
        }
    }
}

/// The row with the content of its files put back, or `None` if it has no files.
pub(super) fn with_file_contents(payload: &str, directory: &Path) -> Result<Option<Value>, JSONRPCErrorError> {
    if !payload.contains(QUEUE_CONTENT_FILE) {
        return Ok(None);
    }
    let mut row: Value = serde_json::from_str(payload).map_err(queue_error)?;
    let submissions = row.get_mut("submissions").and_then(Value::as_array_mut).into_iter().flatten();
    for content in submissions {
        load_content(content, directory)?;
    }
    let inputs = row.get_mut("executionInputs").and_then(Value::as_object_mut);
    for content in inputs.into_iter().flat_map(|inputs| inputs.values_mut()) {
        load_content(content, directory)?;
    }
    Ok(Some(row))
}

fn load_content(content: &mut Value, directory: &Path) -> Result<(), JSONRPCErrorError> {
    // Only KD4 writes the row, and no submission has a field of this name.
    let Some(hash) = content.get(QUEUE_CONTENT_FILE).and_then(Value::as_str) else {
        return Ok(());
    };
    let damaged = |reason: &dyn std::fmt::Display| {
        internal_error(format!("the saved content of a queued message cannot be read: {reason}"))
    };
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(damaged(&"its name is not a hash"));
    }
    let json = std::fs::read_to_string(content_path(directory, hash)).map_err(|error| damaged(&error))?;
    if hex::encode(Sha256::digest(json.as_bytes())) != hash {
        return Err(damaged(&"it has changed"));
    }
    *content = serde_json::from_str(&json).map_err(|error| damaged(&error))?;
    Ok(())
}

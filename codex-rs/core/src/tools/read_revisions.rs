//! Owns the exact text of file revisions that this process showed or wrote, so that a patch bound to one
//! of them can be merged after another writer changed the file.
//!
//! Every session of the process shares it, because agents hand hashes to each other. It outlives the
//! turn, unlike the sources that `source_changes` watches for notices. It is evidence of what a hash
//! stands for, never of what the file holds now.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;

use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::SourceHashRef;
use codex_utils_path_uri::PathUri;

use crate::tool_history::sha256;
use crate::tool_history::source_path_key;

const MAX_REVISIONS: usize = 2048;
const MAX_REVISION_BYTES: usize = 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

struct Revision {
    file: String,
    sha256: String,
    text: Arc<str>,
}

/// The most recently used revision comes first.
struct Revisions {
    kept: VecDeque<Revision>,
    bytes: usize,
}

static REVISIONS: Mutex<Revisions> = Mutex::new(Revisions { kept: VecDeque::new(), bytes: 0 });

fn file_key(path: &PathUri) -> Option<String> {
    Some(source_path_key(path.to_abs_path().ok()?.as_path()))
}

pub(crate) fn remember(path: &PathUri, text: &str) {
    if text.len() > MAX_REVISION_BYTES {
        return;
    }
    let Some(file) = file_key(path) else { return };
    let sha256 = sha256(text.as_bytes());
    let mut revisions = REVISIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let known = revisions.kept.iter().position(|kept| kept.sha256 == sha256 && kept.file == file);
    if let Some(revision) = known.and_then(|index| revisions.kept.remove(index)) {
        revisions.kept.push_front(revision);
        return;
    }
    revisions.bytes += text.len();
    revisions.kept.push_front(Revision { file, sha256, text: text.into() });
    while revisions.kept.len() > MAX_REVISIONS || revisions.bytes > MAX_TOTAL_BYTES {
        let Some(oldest) = revisions.kept.pop_back() else { break };
        revisions.bytes -= oldest.text.len();
    }
}

/// What a patch wrote is the base of this session's next edit, which often names the hash in its receipt.
pub(crate) fn remember_written(delta: &AppliedPatchDelta) {
    for change in delta.changes() {
        for effect in change.endpoints().source_first() {
            if let (Some(path), Some(text)) = (delta.endpoint_uri(effect.path), effect.after) {
                remember(&path, text);
            }
        }
    }
}

/// The text that `hash` stands for. `None` if it is unknown, or if a short hash fits several revisions.
pub(crate) fn find(path: &PathUri, hash: &SourceHashRef) -> Option<Arc<str>> {
    let file = file_key(path)?;
    let revisions = REVISIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut fitting = revisions.kept.iter().filter(|kept| kept.file == file && hash.matches(&kept.sha256));
    let revision = fitting.next()?;
    fitting.next().is_none().then(|| Arc::clone(&revision.text))
}

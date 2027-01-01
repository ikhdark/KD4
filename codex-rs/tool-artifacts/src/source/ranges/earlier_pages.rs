//! Owns what earlier pages read at a revision, so that a page after them can go on in a file that
//! has only grown.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::PoisonError;

/// Start, length and SHA-256 of bytes that were read.
pub(super) type Chunk = (u64, usize, [u8; 32]);

const MAX_REVISIONS: usize = 256;
/// The next page reads all of this again if the file has grown.
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Pages {
    path: String,
    revision: String,
    /// The file length at the revision.
    pub length: u64,
    pub chunks: Vec<Chunk>,
}

static PAGES: Mutex<VecDeque<Pages>> = Mutex::new(VecDeque::new());

pub(super) fn recall(path: &str, revision: &str) -> Option<Pages> {
    let pages = PAGES.lock().unwrap_or_else(PoisonError::into_inner);
    pages.iter().find(|page| page.revision == revision && page.path == path).cloned()
}

/// Forgets the revision if its pages are too large to check again.
pub(super) fn remember(path: &str, revision: &str, length: u64, chunks: &[Chunk]) {
    let mut pages = PAGES.lock().unwrap_or_else(PoisonError::into_inner);
    let known = pages.iter().position(|page| page.revision == revision && page.path == path);
    let mut page = known.and_then(|index| pages.remove(index)).unwrap_or_else(|| Pages {
        path: path.to_owned(), revision: revision.to_owned(), length, chunks: Vec::new(),
    });
    page.chunks.extend_from_slice(chunks);
    page.chunks.sort_unstable();
    page.chunks.dedup();
    if page.chunks.iter().map(|(_, len, _)| len).sum::<usize>() <= MAX_BYTES {
        pages.push_back(page);
    }
    while pages.len() > MAX_REVISIONS {
        pages.pop_front();
    }
}
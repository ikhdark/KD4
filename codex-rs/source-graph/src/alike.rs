//! Owns whether two versions of one Rust source declare and name the same.

use crate::cache::MAX_SOURCE_BYTES;
use crate::cache::READER_STACK;
use crate::facts::Facts;

/// Whether the graph holds the same for both texts, apart from line numbers: they differ in comments,
/// literals, layout or other code that it does not follow. False if that cannot be told.
pub fn names_alike(before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    if before.len().max(after.len()) as u64 > MAX_SOURCE_BYTES {
        return false;
    }
    let read = |source: &str| -> Facts { crate::syntax::read(source.trim_start_matches('\u{feff}')).without_lines() };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("source-graph".into())
            .stack_size(READER_STACK)
            .spawn_scoped(scope, || read(before) == read(after))
            .is_ok_and(|reader| reader.join().unwrap_or(false))
    })
}

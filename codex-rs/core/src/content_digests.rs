//! Owns identifying files by what they contain now.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The digest of each file, or None for one that is not there.
pub(crate) async fn content_digests(
    paths: impl IntoIterator<Item = PathBuf>,
) -> BTreeMap<PathBuf, Option<String>> {
    let paths = paths.into_iter().collect::<Vec<_>>();
    let read = |path: PathBuf| {
        let content = std::fs::read(&path).ok().map(|content| crate::tool_history::sha256(&content));
        (path, content)
    };
    tokio::task::spawn_blocking(move || paths.into_iter().map(read).collect()).await.unwrap_or_default()
}

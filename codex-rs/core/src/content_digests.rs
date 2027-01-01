//! Owns identifying files by what they contain now.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The digest of each file, or None for one that is not there. A file that cannot be read is left
/// out: nothing is known about it, so two failed reads must not pass for the same content.
pub(crate) async fn content_digests(
    paths: impl IntoIterator<Item = PathBuf>,
) -> BTreeMap<PathBuf, Option<String>> {
    let paths = paths.into_iter().collect::<Vec<_>>();
    let read = |path: PathBuf| match std::fs::read(&path) {
        Ok(content) => Some((path, Some(crate::tool_history::sha256(&content)))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some((path, None)),
        Err(_) => None,
    };
    tokio::task::spawn_blocking(move || paths.into_iter().filter_map(read).collect()).await.unwrap_or_default()
}

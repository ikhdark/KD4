//! Owns the files of one state of a repository: its checkout, a commit, or either with some files replaced.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use crate::lock;
use crate::manifest;
use crate::package::split;

/// Larger files are generated or data, and tell nothing about the architecture.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct Tree {
    root: PathBuf,
    commit: Option<String>,
    /// Sorted, relative to the root, with `/`.
    paths: Vec<String>,
    /// Files whose bytes do not come from the checkout. None is a file that does not exist.
    held: BTreeMap<String, Option<Vec<u8>>>,
}

/// Whether the architecture is read from files with this name.
pub fn is_manifest(path: &str) -> bool {
    manifest::NAMES.contains(&split(path).1)
}

fn is_read(path: &str) -> bool {
    is_manifest(path) || lock::NAMES.contains(&split(path).1)
}

impl Tree {
    pub async fn checkout(cwd: PathBuf) -> Result<Self, String> {
        let files = codex_git_utils::checkout_files(cwd, Vec::new(), true).await?;
        Ok(Self { root: files.repository_root, commit: None, paths: files.paths, held: BTreeMap::new() })
    }

    /// Only the tracked manifests and locks, which are quick to list.
    pub async fn manifests(cwd: PathBuf) -> Result<Self, String> {
        let names = manifest::NAMES.iter().chain(lock::NAMES);
        let patterns = names.flat_map(|name| [(*name).to_owned(), format!("*/{name}")]).collect();
        let files = codex_git_utils::checkout_files(cwd, patterns, false).await?;
        Ok(Self { root: files.repository_root, commit: None, paths: files.paths, held: BTreeMap::new() })
    }

    /// The manifests and locks of a commit. Its other files are listed, and cannot be read.
    pub async fn commit(cwd: PathBuf, revision: String) -> Result<Self, String> {
        let files = codex_git_utils::commit_files(cwd, revision, is_read).await?;
        let mut paths = files.paths;
        paths.sort_unstable();
        let held = files.contents.into_iter().map(|(path, bytes)| (path, Some(bytes))).collect();
        Ok(Self { root: files.repository_root, commit: Some(files.commit_oid), paths, held })
    }

    /// The same state with other bytes for some files, or without them.
    pub fn with(&self, files: BTreeMap<String, Option<Vec<u8>>>) -> Self {
        let mut tree = self.clone();
        for (path, bytes) in files {
            match (tree.paths.binary_search(&path), bytes.is_some()) {
                (Err(at), true) => tree.paths.insert(at, path.clone()),
                (Ok(at), false) => { tree.paths.remove(at); }
                _ => {}
            }
            tree.held.insert(path, bytes);
        }
        tree
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn commit_oid(&self) -> Option<&str> {
        self.commit.as_deref()
    }

    pub(crate) fn paths(&self) -> &[String] {
        &self.paths
    }

    pub(crate) fn holds(&self, path: &str) -> bool {
        self.paths.binary_search_by(|known| known.as_str().cmp(path)).is_ok()
    }

    /// The files in a directory, at any depth.
    pub(crate) fn within<'a>(&'a self, directory: &str) -> &'a [String] {
        if directory.is_empty() {
            return &self.paths;
        }
        let prefix = format!("{directory}/");
        let start = self.paths.partition_point(|path| path.as_str() < prefix.as_str());
        let length = self.paths[start..].partition_point(|path| path.starts_with(&prefix));
        &self.paths[start..start + length]
    }

    pub(crate) fn read(&self, path: &str) -> Option<Vec<u8>> {
        if let Some(held) = self.held.get(path) {
            return held.clone();
        }
        if self.commit.is_some() {
            return None;
        }
        let file = std::fs::File::open(self.root.join(path)).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return None;
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    pub(crate) fn text(&self, path: &str) -> Option<String> {
        String::from_utf8(self.read(path)?).ok()
    }
}

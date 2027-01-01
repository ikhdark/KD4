//! Owns the record of file changes that a patch actually committed.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use codex_utils_path_uri::PathUri;
use serde::Serialize;

use super::edit::new_contents_from_chunks;
use super::error::ApplyPatchError;
use super::manifest::PatchManifestEntry;
use super::manifest;
use super::parser::Hunk;

/// Textual file changes that were actually committed while applying a patch.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedPatchDelta {
    pub(crate) changes: Vec<AppliedPatchChange>,
    pub(crate) exact: bool,
    // Captured before mutation, including deletes; never reconstructed later.
    // Continuity identities: prospective segments keep their requested spelling
    // (see `endpoints::mutation_continuity_identity`), not the guard's fold.
    pub(crate) endpoint_identities: HashMap<PathBuf, String>,
    pub(crate) preimage_modes: HashMap<PathBuf, String>,
    pub(crate) manifest: manifest::PatchManifest,
    pub(crate) merged: Vec<MergedFile>,
}

/// A file that had changed since the revision that the patch names. Its text holds both edits.
#[derive(Clone, Debug, PartialEq)]
pub struct MergedFile {
    pub path: PathUri,
    /// The change that the patch did not know of, as a bounded diff.
    pub later_change: std::sync::Arc<str>,
}

const FAILED_AFTER_CHANGES: &str = "Patch failed after applying these changes:\n";
const CHANGES_MAY_BE_UNLISTED: &str = "Additional filesystem changes may not be listed.\n";
const RESOLVE_CLEANUP_FIRST: &str =
    "Resolve the retained cleanup before any further writes; do not replay the patch.\n";
const INSPECT_BEFORE_RETRY: &str =
    "Inspect the current files before retrying the remaining changes; do not retry the whole patch.\n";

impl AppliedPatchDelta {
    pub(super) fn empty() -> Self {
        Self { changes: Vec::new(), exact: true, endpoint_identities: HashMap::new(), preimage_modes: HashMap::new(), manifest: Default::default(), merged: Vec::new() }
    }

    /// The files that hold a change which the patch did not know of, beside its own.
    pub fn merged(&self) -> &[MergedFile] {
        &self.merged
    }

    pub fn changes(&self) -> &[AppliedPatchChange] {
        &self.changes
    }

    pub fn unattempted(hunks: &[Hunk], cwd: &PathUri) -> Self {
        Self { manifest: manifest::PatchManifest::new(hunks, cwd), ..Self::empty() }
    }

    pub fn rejected(hunks: &[Hunk], cwd: &PathUri, error: &ApplyPatchError) -> Self {
        let mut delta = Self::unattempted(hunks, cwd);
        delta.manifest.reject(error);
        delta
    }

    pub fn manifest(&self) -> Vec<PatchManifestEntry> { self.manifest.snapshot() }

    /// The captured continuity URI, never a guessed spelling or a fresh lookup.
    pub fn endpoint_uri(&self, path: &std::path::Path) -> Option<PathUri> {
        self.endpoint_identities.get(path).and_then(|identity| PathUri::parse(identity).ok())
    }

    pub(super) fn endpoint_path(&self, path: &std::path::Path) -> PathBuf {
        self.endpoint_uri(path).map_or_else(|| path.to_path_buf(), |uri| uri.to_path_buf())
    }

    /// Continuity paths only. Original spellings and executor URIs remain in
    /// `changes()` for display, recovery and mutation authority.
    pub fn endpoint_change(&self, change: &AppliedPatchChange) -> AppliedPatchChange {
        let mut result = change.clone();
        if let Some(uri) = self.endpoint_uri(&change.path) {
            result.path = uri.to_path_buf();
            result.path_uri = uri;
        }
        if let AppliedPatchFileChange::Update { move_path: Some(path), .. } = &mut result.change {
            *path = self.endpoint_path(path);
            result.move_path_uri = change.move_path_uri.as_ref().map(|uri| {
                self.endpoint_uri(&uri.to_path_buf()).unwrap_or_else(|| uri.clone())
            });
        }
        result
    }

    pub fn retained_endpoint_bytes(&self) -> usize {
        self.endpoint_identities.iter().map(|(path, identity)| path.as_os_str().len().saturating_add(identity.len())).fold(0usize, usize::saturating_add)
    }

    pub fn preimage_modes(&self) -> &HashMap<PathBuf, String> {
        &self.preimage_modes
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn is_exact(&self) -> bool {
        self.exact
    }

    /// Restoration can leave a displaced file even when every requested path
    /// returned to its preimage. Such a receipt is not safe to replay.
    pub fn has_cleanup(&self) -> bool {
        self.manifest.cleanup().next().is_some()
    }

    pub fn has_no_effects(&self) -> bool {
        self.is_empty() && self.is_exact() && !self.has_cleanup()
    }

    /// Recovery guidance for a failed or cancelled operation, including any
    /// earlier attempts whose changes have been appended to this delta.
    pub fn failure_summary(&self) -> String {
        if self.has_no_effects() {
            return String::new();
        }
        let mut summary = String::new();
        if !self.is_empty() {
            summary.push_str(FAILED_AFTER_CHANGES);
        }
        for cleanup in self.manifest.cleanup() {
            let _ = writeln!(summary, "Cleanup required at {}: {}", cleanup.retained_path, cleanup.message);
        }
        for applied in self.changes() {
            let path = applied.path.display();
            match &applied.change {
                AppliedPatchFileChange::Add { .. } => {
                    let _ = writeln!(summary, "A {path}");
                }
                AppliedPatchFileChange::Delete { .. } => {
                    let _ = writeln!(summary, "D {path}");
                }
                AppliedPatchFileChange::Update { move_path, .. } => {
                    if let Some(destination) = move_path {
                        let _ = writeln!(summary, "M {path} -> {}", destination.display());
                    } else {
                        let _ = writeln!(summary, "M {path}");
                    }
                }
            }
        }
        if !self.is_exact() {
            summary.push_str(CHANGES_MAY_BE_UNLISTED);
        }
        if self.has_cleanup() {
            summary.push_str(RESOLVE_CLEANUP_FIRST);
        } else {
            summary.push_str(INSPECT_BEFORE_RETRY);
        }
        summary
    }

    /// Appends a later committed prefix while preserving the aggregate exactness.
    pub fn append(&mut self, other: Self) {
        for (path, mode) in other.preimage_modes {
            self.preimage_modes.entry(path).or_insert(mode);
        }
        for (path, identity) in other.endpoint_identities {
            if self.endpoint_identities.get(&path).is_some_and(|old| old != &identity) {
                self.exact = false;
            }
            self.endpoint_identities.insert(path, identity);
        }
        self.changes.extend(other.changes);
        self.manifest.append(other.manifest);
        self.merged.extend(other.merged);
        self.exact &= other.exact;
    }
}

impl Default for AppliedPatchDelta {
    fn default() -> Self {
        Self::empty()
    }
}

/// A committed file change, preserved in the order it was applied.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedPatchChange {
    pub path: PathBuf,
    pub change: AppliedPatchFileChange,
    /// Exact replacement bytes accepted by the mutation owner, never a reread.
    /// None for deletions and a move whose destination was already identical.
    pub write_receipt: Option<AppliedPatchWriteReceipt>,
    // The public paths are presentation values, not executor authority.
    pub(crate) path_uri: PathUri,
    pub(crate) move_path_uri: Option<PathUri>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AppliedPatchWriteReceipt {
    pub sha256: String,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<(String, String)>,
}

/// Per-location effects, not a replacement for the operation (e.g. a rename).
/// Absent text means no file. Delta exactness still governs unknown effects.
#[derive(Clone, Copy)]
pub struct AppliedPatchEndpoint<'a> {
    pub path: &'a std::path::Path,
    /// Do not infer an executor URI from a display path on an inexact move.
    pub uri: Option<&'a PathUri>,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
}

pub struct AppliedPatchEndpoints<'a> {
    pub source: AppliedPatchEndpoint<'a>,
    pub destination: Option<AppliedPatchEndpoint<'a>>,
}

impl<'a> AppliedPatchEndpoints<'a> {
    /// Source first for lineage. Reverse within a move for publication order.
    pub fn source_first(self) -> impl DoubleEndedIterator<Item = AppliedPatchEndpoint<'a>> {
        std::iter::once(self.source).chain(self.destination)
    }
}

impl AppliedPatchChange {
    pub fn path_uri(&self) -> &PathUri { &self.path_uri }
    pub fn move_path_uri(&self) -> Option<&PathUri> { self.move_path_uri.as_ref() }

    pub fn endpoints(&self) -> AppliedPatchEndpoints<'_> {
        let (before, after, destination) = match &self.change {
            AppliedPatchFileChange::Add { content, overwritten_content } => {
                (overwritten_content.as_deref(), Some(content.as_str()), None)
            }
            AppliedPatchFileChange::Delete { content } => (Some(content.as_str()), None, None),
            AppliedPatchFileChange::Update {
                move_path, old_content, new_content, overwritten_move_content,
            } => {
                let destination = move_path.as_deref().map(|path| AppliedPatchEndpoint {
                    path,
                    uri: self.move_path_uri(),
                    before: overwritten_move_content.as_deref(),
                    after: Some(new_content),
                });
                let after = destination.is_none().then_some(new_content.as_str());
                (Some(old_content.as_str()), after, destination)
            }
        };
        AppliedPatchEndpoints {
            source: AppliedPatchEndpoint {
                path: &self.path,
                uri: Some(self.path_uri()),
                before,
                after,
            },
            destination,
        }
    }

    /// Bind retry exclusion to operation semantics and bytes, not path alone.
    pub fn matches_hunk(&self, hunk: &Hunk, cwd: &PathUri) -> bool {
        if hunk.resolve_path(cwd).ok().as_ref() != Some(&self.path_uri) { return false; }
        match (hunk, &self.change) {
            (Hunk::AddFile { contents, .. }, AppliedPatchFileChange::Add { content, overwritten_content: None }) => contents == content,
            (Hunk::DeleteFile { .. }, AppliedPatchFileChange::Delete { .. }) => true,
            (Hunk::UpdateFile { chunks, .. }, AppliedPatchFileChange::Update { old_content, new_content, .. }) => {
                hunk.resolve_move_path(cwd).ok() == Some(self.move_path_uri.clone())
                    && new_contents_from_chunks(&self.path_uri, old_content, chunks).ok().as_ref() == Some(new_content)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppliedPatchFileChange {
    Add {
        content: String,
        overwritten_content: Option<String>,
    },
    Delete {
        content: String,
    },
    Update {
        move_path: Option<PathBuf>,
        old_content: String,
        overwritten_move_content: Option<String>,
        new_content: String,
    },
}

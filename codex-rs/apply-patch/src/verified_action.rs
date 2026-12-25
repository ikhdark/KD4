//! Owns a verified patch with its prepared changes.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;

use super::PublicationPolicy;
use super::approval_diff::AppliedPatch;
use super::parser::FileRevisionGuard;
use super::parser::Hunk;
use super::preflight;

#[derive(Debug, PartialEq)]
pub enum ApplyPatchFileChange {
    Add {
        content: String,
    },
    Delete {
        content: String,
    },
    Update {
        unified_diff: String,
        move_path: Option<PathUri>,
        /// new_content that will result after the unified_diff is applied.
        new_content: Arc<str>,
    },
}

/// A verified patch with prepared file changes and absolute paths.
#[derive(Debug, PartialEq)]
pub struct ApplyPatchAction {
    pub(crate) changes: HashMap<PathUri, ApplyPatchFileChange>,
    pub(crate) endpoints: preflight::endpoints::MutationEndpoints,
    pub(crate) destination_preimages: HashMap<PathUri, Option<String>>,
    pub(crate) prepared: Vec<Option<AppliedPatch>>,
    pub(crate) prepared_hunks: Vec<Hunk>,
    pub(crate) prepared_guards: Vec<FileRevisionGuard>,
    pub(crate) prepared_request_sha256: [u8; 32],

    /// The canonical patch body bound to this verification.
    pub patch: String,

    /// The working directory that was used to resolve relative paths in the patch.
    pub cwd: PathUri,
}

pub(super) fn prepared_request_sha256(patch: &str, cwd: &PathUri) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(patch.len().to_le_bytes());
    hash.update(patch.as_bytes());
    hash.update(cwd.to_string().as_bytes());
    hash.finalize().into()
}

impl ApplyPatchAction {
    /// All mutation spellings, including aliases collapsed in the presentation diff.
    pub fn mutation_endpoints(&self) -> impl Iterator<Item = (&PathUri, &PathUri)> {
        self.endpoints.resolved.iter().filter(|(_, target)| target.mutated)
            .map(|(path, target)| (path, &target.continuity))
    }

    pub fn check_publications(&self, policy: PublicationPolicy) -> Result<(), &'static str> {
        self.check_candidates(&self.prepared, policy, false)
    }

    pub(super) fn check_candidates(
        &self, prepared: &[Option<AppliedPatch>], policy: PublicationPolicy, rebased_only: bool,
    ) -> Result<(), &'static str> {
        for (index, hunk) in self.prepared_hunks.iter().enumerate() {
            if rebased_only && self.prepared[index] == prepared[index] { continue; }
            let (before, after) = match hunk {
                Hunk::DeleteFile { .. } => continue,
                Hunk::AddFile { contents, .. } => (None, contents.as_str()),
                Hunk::UpdateFile { .. } => {
                    let edit = prepared[index].as_ref().ok_or("missing prepared publication")?;
                    (Some(edit.original_contents.as_ref()), edit.new_contents.as_ref())
                }
            };
            let source = hunk.resolve_path(&self.cwd).map_err(|_| "invalid publication source")?;
            let destination = hunk.resolve_move_path(&self.cwd).map_err(|_| "invalid publication destination")?;
            let destination = destination.as_ref().unwrap_or(&source);
            let actual_source = &self.endpoints.resolved[&source].continuity;
            let actual_destination = &self.endpoints.resolved[destination].continuity;
            if let Some(reason) = policy(&source, before, destination, after) {
                return Err(reason);
            }
            if (&source != actual_source || destination != actual_destination)
                && let Some(reason) = policy(actual_source, before, actual_destination, after)
            {
                return Err(reason);
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Returns the changes that would be made by applying the patch.
    pub fn changes(&self) -> &HashMap<PathUri, ApplyPatchFileChange> {
        &self.changes
    }

    pub fn revision_guards(&self) -> &[FileRevisionGuard] {
        &self.prepared_guards
    }

    /// Whether this action is one verified, create-only write of these bytes.
    pub fn is_single_creation(&self, path: &PathUri, content: &str) -> bool {
        let [hunk @ Hunk::AddFile { contents, .. }] = self.prepared_hunks.as_slice() else {
            return false;
        };
        self.changes.len() == 1
            && contents == content
            && hunk.resolve_path(&self.cwd).ok().as_ref() == Some(path)
            && self.destination_preimages.get(path) == Some(&None)
    }

    /// The first source for each prepared update, before any chained sections.
    /// Build once on demand for a repeat-write audit, not on cold publications.
    pub fn preview_preimages(&self) -> HashMap<PathUri, &str> {
        let mut sources = HashMap::new();
        for (hunk, prepared) in self.prepared_hunks.iter().zip(&self.prepared) {
            if let (Hunk::UpdateFile { .. }, Some(update)) = (hunk, prepared)
                && let Ok(path) = hunk.resolve_path(&self.cwd)
            {
                sources.entry(path).or_insert(update.original_contents.as_ref());
            }
        }
        sources
    }

    /// Source bytes observed for the single verified Update of this path.
    /// Repeated updates are intermediate states, not an operation preimage.
    pub fn update_preimage(&self, path: &PathUri) -> Option<&str> {
        let mut matching = self.prepared_hunks.iter().zip(&self.prepared).filter_map(
            |(hunk, update)| {
                (hunk.resolve_path(&self.cwd).ok().as_ref() == Some(path))
                    .then_some(update.as_ref())
            },
        );
        let first = matching.next()??;
        matching.next().is_none().then_some(&first.original_contents)
    }

    /// Content an Add target or move destination had at verification, or
    /// `None` when it was absent. Application refuses to proceed if it changed,
    /// so a projection may show it as the content the patch displaces.
    pub fn destination_preimage(&self, path: &PathUri) -> Option<&str> {
        self.destination_preimages.get(path).and_then(Option::as_deref)
    }
}

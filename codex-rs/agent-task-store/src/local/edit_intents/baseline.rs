//! Resolve tool declarations before replacing any durable advisory rows.
//! Persisted EditIntent always has a concrete revision, including on replay.
use super::{EditIntent, EditIntentRegion};
use crate::{Assignment, Attempt, RepoScope, SourceManifest, StoreError, StoreResult};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// Base revision recorded for a file that did not exist at dispatch, spelled
/// like the `absent` guard of a patch.
const ABSENT_BASE_REVISION: &str = "absent";

/// What a dispatch manifest establishes about one declared path.
enum DispatchBase {
    Content(String),
    Absent,
    /// Outside the captured scopes, a directory, or an ambiguous alias.
    Unknown,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum EditIntentRequest {
    Explicit(EditIntent),
    Dispatch {
        path: String,
        region: Option<EditIntentRegion>,
    },
}

const BASE_REVISION_REQUIRED: &str = "edit intent needs a bounded nonempty base revision";
const REGION_MUST_BE_INCLUSIVE: &str = "edit intent needs a valid inclusive region";

impl EditIntentRequest {
    pub(super) fn normalize(&mut self, root: &Path) -> StoreResult<()> {
        let (path, region) = match self {
            Self::Explicit(intent) => {
                let base = &intent.base_revision;
                if base.trim().is_empty() || base.len() > 256 || base.contains(['\0', '\r', '\n']) {
                    return Err(StoreError::InvalidAssignment(
                        BASE_REVISION_REQUIRED.into(),
                    ));
                }
                (&mut intent.path, &intent.region)
            }
            Self::Dispatch { path, region } => (path, &*region),
        };
        *path = crate::normalize_repo_path(root, path)?;
        if region.as_ref().is_some_and(|r| r.start == 0 || r.end < r.start) {
            return Err(StoreError::InvalidAssignment(
                REGION_MUST_BE_INCLUSIVE.into(),
            ));
        }
        Ok(())
    }
}

fn no_dispatch_content_hash(path: impl std::fmt::Display) -> String {
    format!("no dispatch content hash for {path}; supply an explicit base_revision")
}

pub(super) fn resolve(
    requests: Vec<EditIntentRequest>,
    assignment: &Assignment,
    current: &Attempt,
    root: &Path,
) -> StoreResult<Vec<EditIntent>> {
    let mut manifest = None;
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for request in requests {
        let intent = match request {
            EditIntentRequest::Explicit(intent) => intent,
            EditIntentRequest::Dispatch { path, region } => {
                let baseline = match &manifest {
                    Some(baseline) => baseline,
                    None => manifest.insert(crate::write_contract::intent_manifest(
                        assignment,
                        current.amendment.as_ref(),
                    )?),
                };
                match dispatch_base(baseline, &path, root)? {
                    DispatchBase::Content(base_revision) => EditIntent {
                        path,
                        region,
                        base_revision,
                    },
                    // A file without a base has no base lines to divide between
                    // writers, so its creation is declared as a whole.
                    DispatchBase::Absent => EditIntent {
                        path,
                        region: None,
                        base_revision: ABSENT_BASE_REVISION.into(),
                    },
                    DispatchBase::Unknown => {
                        return Err(StoreError::InvalidAssignment(no_dispatch_content_hash(path)));
                    }
                }
            }
        };
        if seen.insert(intent.clone()) {
            unique.push(intent);
        }
    }
    Ok(unique)
}

/// Never substitutes a live read, a peer's revision, or an earlier attempt's
/// manifest for the declared coordinates.
fn dispatch_base(baseline: &SourceManifest, path: &str, root: &Path) -> StoreResult<DispatchBase> {
    let exact = baseline.entries.iter().find(|entry| entry.path == path);
    let entry = if exact.is_some() {
        exact
    } else {
        let paths = std::iter::once(path.to_string())
            .chain(baseline.entries.iter().map(|entry| entry.path.clone()))
            .collect::<Vec<_>>();
        let keys = crate::scope::ownership_path_identity_keys(root, &paths)?;
        let mut aliases = baseline.entries.iter().zip(&keys[1..])
            .filter(|(_, key)| **key == keys[0]);
        match (aliases.next(), aliases.next()) {
            (Some((entry, _)), None) => Some(entry),
            (Some(_), Some(_)) => return Ok(DispatchBase::Unknown),
            (None, _) => None,
        }
    };
    if let Some(entry) = entry {
        return Ok(match &entry.content_hash {
            _ if !entry.existed => DispatchBase::Absent,
            Some(hash) => DispatchBase::Content(hash.clone()),
            None => DispatchBase::Unknown,
        });
    }
    // Capture is complete within its scopes, so a covered path without an entry
    // was absent, unless entries below it show that it named a directory.
    let below = RepoScope {
        path: path.to_string(),
        recursive: true,
    };
    if baseline
        .entries
        .iter()
        .any(|entry| below.covers_path(&entry.path))
    {
        return Ok(DispatchBase::Unknown);
    }
    let mut observer = crate::scope::CaseObserver::new(root)?;
    let captured = baseline
        .scopes
        .iter()
        .any(|scope| observer.covers(scope, path, false));
    Ok(if captured {
        DispatchBase::Absent
    } else {
        DispatchBase::Unknown
    })
}

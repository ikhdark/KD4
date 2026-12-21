//! Resolve tool declarations before replacing any durable advisory rows.
//! Persisted EditIntent always has a concrete revision, including on replay.
use super::{EditIntent, EditIntentRegion};
use crate::{Assignment, Attempt, StoreError, StoreResult};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum EditIntentRequest {
    Explicit(EditIntent),
    Dispatch {
        path: String,
        region: Option<EditIntentRegion>,
    },
}

impl EditIntentRequest {
    pub(super) fn normalize(&mut self, root: &Path) -> StoreResult<()> {
        let (path, region) = match self {
            Self::Explicit(intent) => {
                let base = &intent.base_revision;
                if base.trim().is_empty() || base.len() > 256 || base.contains(['\0', '\r', '\n']) {
                    return Err(StoreError::InvalidAssignment(
                        "edit intent needs a bounded nonempty base revision".into(),
                    ));
                }
                (&mut intent.path, &intent.region)
            }
            Self::Dispatch { path, region } => (path, &*region),
        };
        *path = crate::normalize_repo_path(root, path)?;
        if region.as_ref().is_some_and(|r| r.start == 0 || r.end < r.start) {
            return Err(StoreError::InvalidAssignment(
                "edit intent needs a valid inclusive region".into(),
            ));
        }
        Ok(())
    }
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
                // Never substitute a live read, a peer's revision, or an
                // earlier attempt's manifest for the declared coordinates.
                let exact = baseline.entries.iter().find(|entry| entry.path == path);
                let entry = if exact.is_some() {
                    exact
                } else {
                    let paths = std::iter::once(path.clone())
                        .chain(baseline.entries.iter().map(|entry| entry.path.clone()))
                        .collect::<Vec<_>>();
                    let keys = crate::scope::ownership_path_identity_keys(root, &paths)?;
                    let mut aliases = baseline.entries.iter().zip(&keys[1..])
                        .filter(|(_, key)| **key == keys[0]);
                    match (aliases.next(), aliases.next()) {
                        (Some((entry, _)), None) => Some(entry),
                        _ => None,
                    }
                };
                let base_revision = entry.filter(|entry| entry.existed)
                    .and_then(|entry| entry.content_hash.clone())
                    .ok_or_else(|| StoreError::InvalidAssignment(format!(
                        "no dispatch content hash for {path}; supply an explicit base_revision"
                    )))?;
                EditIntent { path, region, base_revision }
            }
        };
        if seen.insert(intent.clone()) {
            unique.push(intent);
        }
    }
    Ok(unique)
}

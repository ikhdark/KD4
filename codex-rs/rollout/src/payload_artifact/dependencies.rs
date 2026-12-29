//! The versions of payload objects that one read depended on.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use super::KIND;
use super::PayloadBodyVersion;
use super::objects;
use super::root;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadDependencyVersion {
    pub(crate) path: PathBuf,
    stamp: DependencyStamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DependencyStamp {
    Present(PayloadBodyVersion),
    Missing,
    Unknown,
}

impl PayloadDependencyVersion {
    // Keep the first observation, but never hide a changed or uncertain stamp
    // behind an earlier stable one.
    pub(crate) fn record(self, paths: &mut BTreeMap<PathBuf, Self>) {
        paths
            .entry(self.path.clone())
            .and_modify(|first| {
                if first.stamp != self.stamp {
                    first.stamp = DependencyStamp::Unknown;
                }
            })
            .or_insert(self);
    }
}

fn dependency_stamp(path: &Path) -> DependencyStamp {
    if let Some(version) = PayloadBodyVersion::at_path(path) {
        DependencyStamp::Present(version)
    } else if matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        DependencyStamp::Missing
    } else {
        // An inaccessible or unsupported file is not a stable absence.
        DependencyStamp::Unknown
    }
}

fn versions(directory: &Path, p: &serde_json::Value) -> io::Result<Vec<PayloadDependencyVersion>> {
    Ok(objects(directory, p)?
        .into_iter()
        .map(|(path, _)| PayloadDependencyVersion {
            stamp: dependency_stamp(&path),
            path,
        })
        .collect())
}

pub(crate) fn named_payload_version(path: &Path, line: &str) -> Vec<PayloadDependencyVersion> {
    let Ok(r) = serde_json::from_str::<serde_json::Value>(line) else {
        return vec![];
    };
    if r["type"] != KIND {
        return vec![];
    }
    versions(&root(path), &r["payload"]).unwrap_or_default()
}

pub async fn payload_dependencies_unchanged(versions: &[PayloadDependencyVersion]) -> bool {
    let versions = versions.to_vec();
    tokio::task::spawn_blocking(move || {
        versions.iter().all(|version| {
            matches!(version.stamp, DependencyStamp::Present(_)) && version_matches(version)
        })
    })
    .await
    .unwrap_or(false)
}

/// Unlike [`payload_dependencies_unchanged`], a payload that was missing still
/// matches while it stays missing: a known gap is read again only once a named
/// payload appears, is replaced, or is repaired.
pub async fn payload_versions_match(versions: &[PayloadDependencyVersion]) -> bool {
    let versions = versions.to_vec();
    tokio::task::spawn_blocking(move || versions.iter().all(version_matches))
        .await
        .unwrap_or(false)
}

fn version_matches(version: &PayloadDependencyVersion) -> bool {
    !matches!(version.stamp, DependencyStamp::Unknown)
        && dependency_stamp(&version.path) == version.stamp
}

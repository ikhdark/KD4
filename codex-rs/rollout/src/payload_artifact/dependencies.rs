use std::collections::BTreeMap;
use std::io;
use std::io::BufRead;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use super::INLINE_BYTES;
use super::KIND;
use super::PayloadBodyVersion;
use super::may_be_reference;
use super::objects;
use super::replay_chunks;
use super::root;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayloadDependencyVersion {
    pub(crate) path: PathBuf,
    absent_selector: bool,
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
    // behind an earlier stable one. Only selectors may certify a healthy absence.
    pub(crate) fn record(self, paths: &mut BTreeMap<PathBuf, Self>) {
        paths
            .entry(self.path.clone())
            .and_modify(|first| {
                if first.stamp != self.stamp {
                    first.stamp = DependencyStamp::Unknown;
                }
                first.absent_selector &= self.absent_selector && first.stamp == DependencyStamp::Missing;
            })
            .or_insert(self);
    }
}

/// A native change stamp for one resolved physical rollout, used only to
/// reuse an already decoded, version-scoped read projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutHistoryVersion {
    physical: PathBuf,
    stamp: PayloadBodyVersion,
}

impl RolloutHistoryVersion {
    pub async fn read(path: &Path) -> Option<Self> {
        let physical = crate::try_existing_rollout_path(path).await.ok().flatten()?;
        tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            let mut file = crate::open_regular_rollout_identity_file(&physical).ok()?;
            let stamp = PayloadBodyVersion::from_file(&file)?;
            if physical.extension().is_some_and(|extension| extension == "jsonl") {
                file.seek(std::io::SeekFrom::End(-1)).ok()?;
                let mut tail = [0];
                file.read_exact(&mut tail).ok()?;
                // Never cache a projection of an unterminated live append.
                if tail != *b"\n" || PayloadBodyVersion::from_file(&file)? != stamp {
                    return None;
                }
            }
            Some(Self { physical, stamp })
        }).await.ok().flatten()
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
    let selected = objects(directory, p)?;
    let mut out = Vec::new();
    let selected_blocks = selected[0]
        .0
        .extension()
        .is_some_and(|e| e == replay_chunks::SUFFIX);
    if selected_blocks {
        let h = p["sha256"].as_str().ok_or_else(|| io::Error::other("missing payload hash"))?;
        out.push(PayloadDependencyVersion {
            path: directory.join(format!("{h}.json")),
            stamp: DependencyStamp::Missing,
            absent_selector: true,
        });
    }
    for (path, _) in selected {
        let mut stamp = dependency_stamp(&path);
        // If the selected legacy shadow vanished before stamping, hydration
        // can switch to unobserved blocks. Neither a good nor a degraded page
        // may be reused from this inconsistent snapshot.
        if !selected_blocks && p.get(replay_chunks::KEY).is_some() && stamp == DependencyStamp::Missing {
            stamp = DependencyStamp::Unknown;
        }
        out.push(PayloadDependencyVersion {
            stamp,
            path,
            absent_selector: false,
        });
    }
    Ok(out)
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

enum DependencyLine<'a> {
    End,
    Ignored,
    Candidate(&'a str),
}

// A candidate can contain up to INLINE_BYTES - 1 content bytes and a CRLF.
const DEPENDENCY_LINE_LOOKAHEAD: usize = INLINE_BYTES + 1;

fn read_dependency_line<'a>(
    reader: &mut impl BufRead,
    line: &'a mut Vec<u8>,
) -> io::Result<DependencyLine<'a>> {
    line.clear();
    if reader
        .by_ref()
        .take(DEPENDENCY_LINE_LOOKAHEAD as u64)
        .read_until(b'\n', line)?
        == 0
    {
        return Ok(DependencyLine::End);
    }
    if line.len() == DEPENDENCY_LINE_LOOKAHEAD && line.last() != Some(&b'\n') {
        reader.skip_until(b'\n')?;
        return Ok(DependencyLine::Ignored);
    }
    let content = match line.strip_suffix(b"\n") {
        Some(content) => content.strip_suffix(b"\r").unwrap_or(content),
        None => line.as_slice(),
    };
    match std::str::from_utf8(content) {
        Ok(text) if may_be_reference(text) => Ok(DependencyLine::Candidate(text)),
        _ => Ok(DependencyLine::Ignored),
    }
}

pub async fn payload_dependencies_unchanged(versions: &[PayloadDependencyVersion]) -> bool {
    let versions = versions.to_vec();
    tokio::task::spawn_blocking(move || {
        versions.iter().all(|version| {
            (matches!(version.stamp, DependencyStamp::Present(_)) || version.absent_selector)
                && version_matches(version)
        })
    })
    .await
    .unwrap_or(false)
}

/// Stamps every payload a rollout names, so a known payload gap can be reused.
/// Skip records that cannot name a payload: no artifact change repairs them.
pub(crate) async fn named_payload_versions_for_backfill(
    path: &Path,
    stop: crate::metadata::BackfillReadStop,
) -> io::Result<Vec<PayloadDependencyVersion>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use crate::metadata::BackfillReader;
        stop.check()?;
        let (physical, file) = crate::compression::open_rollout_file_with_retry(&path)?;
        let file = BackfillReader(file, Some(&stop));
        let input = crate::compression::scan_input(&physical, file)?;
        let mut reader = std::io::BufReader::new(BackfillReader(input, Some(&stop)));
        let mut paths = BTreeMap::new();
        let mut line = Vec::new();
        loop {
            stop.check()?;
            let text = match read_dependency_line(&mut reader, &mut line)? {
                DependencyLine::End => break,
                DependencyLine::Ignored => continue,
                DependencyLine::Candidate(text) => text,
            };
            let Ok(record) = serde_json::from_str::<serde_json::Value>(text) else {
                continue;
            };
            if record["type"] != KIND {
                continue;
            }
            for version in versions(&root(&path), &record["payload"]).unwrap_or_default() {
                version.record(&mut paths);
            }
        }
        Ok(paths.into_values().collect())
    })
    .await
    .map_err(io::Error::other)?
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
    if version.absent_selector {
        return matches!(std::fs::symlink_metadata(&version.path), Err(e) if e.kind()==io::ErrorKind::NotFound);
    }
    !matches!(version.stamp, DependencyStamp::Unknown)
        && dependency_stamp(&version.path) == version.stamp
}

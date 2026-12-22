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
    strict_utf8: bool,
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
        if strict_utf8 {
            validate_oversized_dependency_line(reader, line)?;
        } else {
            reader.skip_until(b'\n')?;
        }
        return Ok(DependencyLine::Ignored);
    }
    let content = match line.strip_suffix(b"\n") {
        Some(content) => content.strip_suffix(b"\r").unwrap_or(content),
        None => line.as_slice(),
    };
    match std::str::from_utf8(content) {
        Ok(text) if may_be_reference(text) => Ok(DependencyLine::Candidate(text)),
        Err(_) if strict_utf8 => Err(invalid_dependency_utf8()),
        _ => Ok(DependencyLine::Ignored),
    }
}

fn invalid_dependency_utf8() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "stream did not contain valid UTF-8")
}

fn validate_oversized_dependency_line(
    reader: &mut impl BufRead,
    chunk: &mut Vec<u8>,
) -> io::Result<()> {
    loop {
        let terminated = chunk.last() == Some(&b'\n');
        let complete = terminated || chunk.len() < DEPENDENCY_LINE_LOOKAHEAD;
        let carry = match std::str::from_utf8(chunk) {
            Ok(_) if complete => return Ok(()),
            Ok(_) => 0,
            Err(error) if !complete && error.error_len().is_none() => {
                // Keep only a split UTF-8 code point across bounded reads.
                let start = error.valid_up_to();
                chunk.copy_within(start.., 0);
                chunk.len() - start
            }
            Err(_) => {
                // As with read_line, an I/O error later in this same line
                // takes precedence over invalid UTF-8.
                if !complete {
                    reader.skip_until(b'\n')?;
                }
                return Err(invalid_dependency_utf8());
            }
        };
        chunk.truncate(carry);
        reader
            .by_ref()
            .take((DEPENDENCY_LINE_LOOKAHEAD - carry) as u64)
            .read_until(b'\n', chunk)?;
    }
}

/// Cold-cache reference discovery only; verification remains in the canonical
/// hydrator. Warm pages stat these dependencies without replaying history.
pub async fn payload_dependency_versions(path: &Path) -> io::Result<Vec<PayloadDependencyVersion>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (physical, file) = crate::compression::open_rollout_file_with_retry(&path)?;
        let input = crate::compression::scan_input(&physical, file)?;
        let mut reader = std::io::BufReader::new(input);
        let mut paths = BTreeMap::new();
        let mut line = Vec::new();
        loop {
            let text = match read_dependency_line(&mut reader, &mut line, true)? {
                DependencyLine::End => break,
                DependencyLine::Ignored => continue,
                DependencyLine::Candidate(text) => text,
            };
            let record: serde_json::Value =
                serde_json::from_str(text).map_err(io::Error::other)?;
            if record["type"] != KIND {
                continue;
            }
            for version in versions(&root(&path), &record["payload"])? {
                version.record(&mut paths);
            }
        }
        Ok(paths.into_values().collect())
    })
    .await
    .map_err(io::Error::other)?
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
/// Unlike [`payload_dependency_versions`], records that cannot name a payload
/// are skipped instead of failing the scan: no artifact change repairs them.
pub async fn named_payload_versions(path: &Path) -> io::Result<Vec<PayloadDependencyVersion>> {
    scan_named_payload_versions(path, None).await
}

pub(crate) async fn named_payload_versions_for_backfill(
    path: &Path,
    stop: crate::metadata::BackfillReadStop,
) -> io::Result<Vec<PayloadDependencyVersion>> {
    scan_named_payload_versions(path, Some(stop)).await
}

async fn scan_named_payload_versions(
    path: &Path,
    stop: Option<crate::metadata::BackfillReadStop>,
) -> io::Result<Vec<PayloadDependencyVersion>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use crate::metadata::BackfillReader;
        let stop = stop.as_ref();
        if let Some(stop) = stop {
            stop.check()?;
        }
        let (physical, file) = crate::compression::open_rollout_file_with_retry(&path)?;
        let file = BackfillReader(file, stop);
        let input = crate::compression::scan_input(&physical, file)?;
        let mut reader = std::io::BufReader::new(BackfillReader(input, stop));
        let mut paths = BTreeMap::new();
        let mut line = Vec::new();
        loop {
            if let Some(stop) = stop {
                stop.check()?;
            }
            let text = match read_dependency_line(&mut reader, &mut line, false)? {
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

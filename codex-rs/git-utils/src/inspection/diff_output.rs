//! Decode Git's combined raw/numstat output and project the captured paths and patch.

use std::path::Path;

use super::CAPTURE_LIMIT;
use super::DiffComparison;
use super::DiffEndpoint;
use super::DiffEndpointKind;
use super::DiffFile;
use super::PatchEncoding;
use super::bounded_warnings;
#[cfg(windows)]
use super::check_inspection_argv;
#[cfg(windows)]
use super::windows_argument_units;
use crate::operations::read::read_git_command;
use crate::revision::valid_oid;
use crate::operations::GitCommandControl;

/// Git emits raw records, then NUL-delimited numstat. Patch captures add
/// a second NUL boundary followed by the exact patch; metadata-only stops
/// after the last record terminator.
pub(super) fn parse_diff(bytes: &[u8], metadata_only: bool) -> Result<(Vec<DiffFile>, &[u8]), String> {
    if bytes.is_empty() {
        return Ok((Vec::new(), bytes));
    }
    let (metadata, patch) = if metadata_only {
        (bytes.strip_suffix(b"\0").ok_or("missing Git metadata terminator")?, &b""[..])
    } else {
        let boundary = bytes
            .windows(2)
            .position(|pair| pair == b"\0\0")
            .ok_or("missing Git patch separator")?;
        (&bytes[..boundary], &bytes[boundary + 2..])
    };
    let metadata = std::str::from_utf8(metadata).map_err(|_| "Git paths require UTF-8")?;
    let mut fields = metadata.split('\0').peekable();
    let mut files = Vec::new();
    while fields.peek().is_some_and(|field| field.starts_with(':')) {
        let raw = fields.next().ok_or("missing Git raw header")?;
        let header = raw[1..].split(' ').collect::<Vec<_>>();
        if header.len() != 5 || !valid_oid(header[2]) || !valid_oid(header[3]) {
            return Err(
                "unsupported Git raw header (unmerged combined diffs are not supported)".into(),
            );
        }
        let old_path = fields.next().ok_or("missing Git raw path")?.to_string();
        let renamed = super::DiffStatus::parse(header[4]) == super::DiffStatus::RenameOrCopy;
        let new_path = if renamed {
            fields
                .next()
                .ok_or("missing Git rename destination")?
                .to_string()
        } else {
            old_path.clone()
        };
        files.push(DiffFile {
            status: header[4].into(),
            old_path,
            new_path,
            old_mode: header[0].into(),
            new_mode: header[1].into(),
            old_oid: header[2].into(),
            new_oid: header[3].into(),
            similarity_percent: if renamed {
                Some(
                    header[4][1..]
                        .parse()
                        .map_err(|_| "invalid Git similarity")?,
                )
            } else {
                None
            },
            binary: false,
            additions: None,
            deletions: None,
        });
    }
    for file in &mut files {
        let stat = fields.next().ok_or("missing Git numstat")?;
        let mut stat = stat.splitn(3, '\t');
        let added = stat.next().ok_or("missing additions")?;
        let deleted = stat.next().ok_or("missing deletions")?;
        let name = stat.next().ok_or("missing numstat path")?;
        let (old, new) = if name.is_empty() {
            (
                fields.next().ok_or("missing numstat source")?,
                fields.next().ok_or("missing numstat destination")?,
            )
        } else {
            (name, name)
        };
        if old != file.old_path || new != file.new_path {
            return Err("Git raw/numstat identity mismatch".into());
        }
        file.binary = added == "-" && deleted == "-";
        if !file.binary {
            file.additions = Some(added.parse().map_err(|_| "invalid additions")?);
            file.deletions = Some(deleted.parse().map_err(|_| "invalid deletions")?);
        }
    }
    if fields.next().is_some() {
        return Err("unexpected Git metadata records".into());
    }
    Ok((files, patch))
}

fn covers(path: &str, name: &str) -> bool {
    name.strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(super) fn covers_file(path: &str, file: &DiffFile) -> bool {
    covers(path, &file.old_path) || covers(path, &file.new_path)
}

/// Keep the exact patch blocks attached to their ordered raw record. Never
/// rerun rename detection on a narrower set of candidates.
pub(super) fn project_after_renames(
    files: Vec<DiffFile>,
    patch: &[u8],
    paths: &[String],
) -> Result<(Vec<DiffFile>, Vec<u8>), String> {
    let blocks = crate::diff_source::patch_file_blocks(&files, patch)?;
    let mut selected = Vec::new();
    let mut exact_patch = Vec::new();
    for (file, (first, second)) in files.into_iter().zip(blocks) {
        if paths
            .iter()
            .any(|path| covers_file(path, &file))
        {
            exact_patch.extend_from_slice(first);
            if let Some(second) = second {
                exact_patch.extend_from_slice(second);
            }
            selected.push(file);
        }
    }
    Ok((selected, exact_patch))
}

/// Literal paths without diff records are checked against the endpoints, so a
/// path matching nothing (e.g. wrong case) is reported, not read as unchanged.
pub(super) fn unmatched_paths(
    root: &Path,
    comparison: DiffComparison,
    endpoints: [&DiffEndpoint; 2],
    paths: &[String],
    files: &[DiffFile],
    control: &GitCommandControl,
) -> Result<Vec<String>, String> {
    let mut unmatched = paths
        .iter()
        .filter(|path| {
            !files
                .iter()
                .any(|file| covers_file(path, file))
        })
        .cloned()
        .collect::<Vec<_>>();
    // Staged index entries absent from HEAD are additions the diff lists. The
    // unstaged endpoints are the index and working tree, so only the index
    // listing below decides; HEAD may hold a path removed from the index.
    let trees = match comparison {
        DiffComparison::Unstaged => Vec::new(),
        DiffComparison::Staged | DiffComparison::Revisions => endpoints
            .iter()
            .filter(|endpoint| endpoint.kind == DiffEndpointKind::CommitTree)
            .filter_map(|endpoint| endpoint.tree_oid.clone())
            .collect(),
    };
    for tree in &trees {
        let prefix = ["--literal-pathspecs", "ls-tree", "-z", "--name-only", tree, "--"];
        probe_unmatched_paths(root, &prefix, &mut unmatched, "Git path check failed", control)?;
    }
    if comparison == DiffComparison::Unstaged {
        let prefix = ["--literal-pathspecs", "ls-files", "-z", "--cached", "--"];
        probe_unmatched_paths(root, &prefix, &mut unmatched, "Git read failed", control)?;
    }
    Ok(unmatched)
}

/// Independent existence probes can be batched without changing the
/// comparison or rerunning rename detection on a subset of candidates.
fn probe_unmatched_paths(
    root: &Path,
    prefix: &[&str],
    unmatched: &mut Vec<String>,
    failure: &str,
    control: &GitCommandControl,
) -> Result<(), String> {
    const TARGET_PATH_UNITS: usize = 12_000;
    let mut pending = std::mem::take(unmatched).into_iter().peekable();
    let mut batch = Vec::new();
    while let Some(first) = pending.next() {
        let mut units = path_argument_units(&first);
        batch.push(first);
        while let Some(next) = pending.peek() {
            let next_units = path_argument_units(next);
            if units.saturating_add(next_units) > TARGET_PATH_UNITS {
                break;
            }
            units += next_units;
            batch.extend(pending.next());
        }
        let args = prefix.iter().copied()
            .chain(batch.iter().map(String::as_str))
            .collect::<Vec<_>>();
        #[cfg(windows)]
        check_inspection_argv(&args)?;
        let output = read_git_command(root, &args, CAPTURE_LIMIT, control)?;
        if !output.status.success() {
            return Err(format!("{failure}: {}", bounded_warnings(&output.stderr)));
        }
        let names = String::from_utf8_lossy(&output.stdout);
        unmatched.extend(
            batch.drain(..).filter(|path| !names.split_terminator('\0').any(|name| covers(path, name))),
        );
    }
    Ok(())
}

fn path_argument_units(path: &str) -> usize {
    #[cfg(windows)]
    return windows_argument_units(path);
    #[cfg(not(windows))]
    return path.len() + 1 + std::mem::size_of::<&str>();
}

/// Keep the wire contract: a single lossless prefix. For mixed-encoding
/// captures, use the readable prefix when it carries more exact bytes than
/// the hex alternative. Hex still handles invalid bytes near the start.
pub(super) fn bounded_patch(patch: &[u8], max_bytes: usize) -> (String, PatchEncoding, usize) {
    let utf8_prefix = |text: &str| {
        let mut end = text.len().min(max_bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        (text[..end].to_string(), PatchEncoding::Utf8, end)
    };
    match std::str::from_utf8(patch) {
        Ok(text) => utf8_prefix(text),
        Err(error) => {
            let hex_bytes = patch.len().min(max_bytes / 2);
            let candidate = &patch[..error.valid_up_to().min(max_bytes)];
            // This prefix has no invalid sequence; a cap may cut a character.
            let valid_bytes = std::str::from_utf8(candidate)
                .map_or_else(|error| error.valid_up_to(), str::len);
            if valid_bytes > hex_bytes
                && let Ok(text) = std::str::from_utf8(&candidate[..valid_bytes])
            {
                return utf8_prefix(text);
            }
            (crate::working_tree::hex(&patch[..hex_bytes]), PatchEncoding::Hex, hex_bytes)
        }
    }
}

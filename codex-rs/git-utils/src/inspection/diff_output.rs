//! Decode Git's combined raw/numstat output and project the captured paths and patch.

use std::path::Path;

use super::CAPTURE_LIMIT;
use super::DiffEndpoint;
use super::DiffEndpointKind;
use super::DiffFile;
use super::PatchEncoding;
use super::bounded_warnings;
use super::check_inspection_argv;
use super::windows_argument_units;
use crate::operations::read::read_git_command_with;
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
        if header.len() != 5 || header[4] == "U" || !valid_oid(header[2]) || !valid_oid(header[3]) {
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

type FileBlocks<'a> = (&'a [u8], Option<&'a [u8]>);

/// Match the ordered Git blocks to their raw file transitions without
/// regenerating or narrowing a diff. A raw T entry consumes its two blocks.
fn patch_file_blocks<'a>(
    files: &[DiffFile],
    patch: &'a [u8],
) -> Result<Vec<FileBlocks<'a>>, String> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in patch.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    if !patch.is_empty() && starts.first() != Some(&0) {
        return Err("missing Git patch block header".into());
    }
    starts.push(patch.len());
    let mut blocks = starts.windows(2).map(|pair| &patch[pair[0]..pair[1]]);
    let mode_matches = |block: &[u8], prefix: &[u8], mode: &str| {
        block
            .split(|byte| *byte == b'\n')
            .nth(1)
            .and_then(|line| line.strip_prefix(prefix))
            == Some(mode.as_bytes())
    };
    let mut grouped = Vec::new();
    for file in files {
        let first = blocks.next().ok_or("missing Git patch block for raw file")?;
        let second = if super::DiffStatus::parse(&file.status) == super::DiffStatus::TypeChange {
            let added = blocks.next().ok_or("missing Git type change addition block")?;
            if !mode_matches(first, b"deleted file mode ", &file.old_mode)
                || !mode_matches(added, b"new file mode ", &file.new_mode)
            {
                return Err("Git raw/patch type change mode mismatch".into());
            }
            Some(added)
        } else {
            None
        };
        grouped.push((first, second));
    }
    if blocks.next().is_some() {
        return Err("unexpected Git patch block without a raw file record".into());
    }
    Ok(grouped)
}

/// Keep the exact patch blocks attached to their ordered raw record. Never
/// rerun rename detection on a narrower set of candidates.
pub(super) fn project_after_renames(
    files: Vec<DiffFile>,
    patch: &[u8],
    paths: &[String],
) -> Result<(Vec<DiffFile>, Vec<u8>), String> {
    let blocks = patch_file_blocks(&files, patch)?;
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
    endpoints: [&DiffEndpoint; 2],
    index: Option<&Path>,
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
    // An addition to the staged index is already covered by a diff record.
    // Unstaged existence probes must use the same private index as the diff.
    for tree in endpoints.iter()
        .filter(|endpoint| endpoint.kind == DiffEndpointKind::CommitTree)
        .filter_map(|endpoint| endpoint.tree_oid.as_deref())
    {
        let prefix = ["--literal-pathspecs", "ls-tree", "-z", "--name-only", tree, "--"];
        probe_unmatched_paths(root, &prefix, None, &mut unmatched, control)?;
    }
    if index.is_some() {
        let prefix = ["--literal-pathspecs", "ls-files", "-z", "--cached", "--"];
        probe_unmatched_paths(root, &prefix, index, &mut unmatched, control)?;
    }
    Ok(unmatched)
}

/// Independent existence probes can be batched without changing the
/// comparison or rerunning rename detection on a subset of candidates.
fn probe_unmatched_paths(
    root: &Path,
    prefix: &[&str],
    index: Option<&Path>,
    unmatched: &mut Vec<String>,
    control: &GitCommandControl,
) -> Result<(), String> {
    const TARGET_PATH_UNITS: usize = 12_000;
    let mut pending = std::mem::take(unmatched).into_iter().peekable();
    let mut batch = Vec::new();
    while let Some(first) = pending.next() {
        let mut units = windows_argument_units(&first);
        batch.push(first);
        while let Some(next) = pending.peek() {
            let next_units = windows_argument_units(next);
            if units.saturating_add(next_units) > TARGET_PATH_UNITS {
                break;
            }
            units += next_units;
            batch.extend(pending.next());
        }
        let args = prefix.iter().copied()
            .chain(batch.iter().map(String::as_str))
            .collect::<Vec<_>>();
        check_inspection_argv(&args)?;
        let output = read_git_command_with(root, &args, index, &[], CAPTURE_LIMIT, control)?;
        if !output.status.success() {
            return Err(format!("Git path check failed: {}", bounded_warnings(&output.stderr)));
        }
        let names = std::str::from_utf8(&output.stdout).map_err(|_| "Git paths require UTF-8")?;
        unmatched.extend(
            batch.drain(..).filter(|path| !names.split_terminator('\0').any(|name| covers(path, name))),
        );
    }
    Ok(())
}

/// Keep the wire contract: a single lossless prefix. For mixed-encoding
/// captures, use the readable prefix when it carries more exact bytes than
/// the hex alternative. Hex still handles invalid bytes near the start.
pub(super) fn bounded_patch(patch: &[u8], max_bytes: usize) -> (String, PatchEncoding, usize) {
    let utf8_prefix = |text: &str| {
        let end = text.floor_char_boundary(max_bytes);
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
            (hex::encode(&patch[..hex_bytes]), PatchEncoding::Hex, hex_bytes)
        }
    }
}

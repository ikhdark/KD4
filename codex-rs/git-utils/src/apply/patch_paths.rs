//! Git patch path inventory from numstat and section headers.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use super::os_string_from_git_path_bytes;
use super::run_git_output_os;
use crate::operations::GitCommandControl;

pub(super) fn patch_has_gitlink_mode(diff: &str) -> bool {
    let mut header = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            header = true;
        } else if line.starts_with("@@") || line == "GIT binary patch" {
            header = false;
        } else if header
            && (["old mode ", "new mode ", "new file mode ", "deleted file mode "]
                .iter()
                .any(|prefix| line.strip_prefix(prefix) == Some("160000"))
                || line.starts_with("index ") && line.ends_with(" 160000"))
        {
            return true;
        }
    }
    false
}

pub(super) struct PatchPaths {
    pub(super) prepare: BTreeSet<OsString>,
    pub(super) changed: Option<BTreeSet<OsString>>,
}

pub(super) fn collect_patch_paths(
    git_root: &Path,
    patch_path: &Path,
    diff: &str,
    reverse: bool,
    git_cfg: &[String],
    control: &GitCommandControl,
) -> io::Result<PatchPaths> {
    let mut args = ["apply", "--numstat", "-z"].map(OsString::from).to_vec();
    if reverse {
        args.push("-R".into());
    }
    args.push(patch_path.as_os_str().to_os_string());
    let output = run_git_output_os(git_root, git_cfg, &args, &[], None, control)?;
    let sections = patch_git_sections(diff);
    if output.status.success()
        && let Some(mut changed) = parse_numstat_paths(&output.stdout)
    {
        let mut prepare = changed.clone();
        let mut rename_sources = BTreeSet::new();
        for section in sections {
            let Some((kind, old, new)) = section.transition else {
                continue;
            };
            let (source, target) = if reverse { (new, old) } else { (old, new) };
            if changed.contains(&target) {
                // Git's apply --numstat reports only the target of a rename
                // or copy. Both paths matter to its private-index checks,
                // but the source of a copy does not itself change.
                prepare.insert(source.clone());
                if kind == TransferKind::Rename {
                    rename_sources.insert(source);
                }
            }
        }
        changed.extend(rename_sources);
        return Ok(PatchPaths {
            prepare,
            changed: Some(changed),
        });
    }

    // Let the real git apply return its exit status and diagnostics for a
    // malformed patch. Header-only paths are not successful outcomes.
    Ok(PatchPaths {
        prepare: paths_from_sections(sections),
        changed: None,
    })
}

fn parse_numstat_paths(output: &[u8]) -> Option<BTreeSet<OsString>> {
    let mut cursor = 0;
    let mut paths = BTreeSet::new();
    while cursor < output.len() {
        let _added = take_delimited(output, &mut cursor, b'\t')?;
        let _deleted = take_delimited(output, &mut cursor, b'\t')?;
        let first_path = take_delimited(output, &mut cursor, 0)?;
        if first_path.is_empty() {
            let old_path = take_delimited(output, &mut cursor, 0)?;
            let new_path = take_delimited(output, &mut cursor, 0)?;
            insert_safe_git_path(&mut paths, old_path);
            insert_safe_git_path(&mut paths, new_path);
        } else {
            insert_safe_git_path(&mut paths, first_path);
        }
    }
    Some(paths)
}

fn take_delimited<'a>(input: &'a [u8], cursor: &mut usize, delimiter: u8) -> Option<&'a [u8]> {
    let start = *cursor;
    let relative_end = input
        .get(start..)?
        .iter()
        .position(|byte| *byte == delimiter)?;
    let end = start.checked_add(relative_end)?;
    *cursor = end.checked_add(1)?;
    Some(&input[start..end])
}

fn insert_safe_git_path(paths: &mut BTreeSet<OsString>, raw_path: &[u8]) {
    if let Some(path) = safe_git_path(raw_path) {
        paths.insert(path);
    }
}

fn safe_git_path(raw_path: &[u8]) -> Option<OsString> {
    if raw_path.is_empty()
        || raw_path.contains(&0)
        || raw_path.split(|byte| *byte == b'/').any(|part| part == b"." || part == b"..")
    {
        return None;
    }
    #[cfg(windows)]
    if raw_path.contains(&b'\\') || std::str::from_utf8(raw_path).is_err() {
        return None;
    }
    let path = os_string_from_git_path_bytes(raw_path.to_vec());
    Path::new(&path)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
        .then_some(path)
}

/// Collect every path referenced by the diff headers inside `diff --git` sections.
pub fn extract_paths_from_patch(diff_text: &str) -> Vec<String> {
    extract_paths_from_patch_os(diff_text)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

fn extract_paths_from_patch_os(diff_text: &str) -> BTreeSet<OsString> {
    paths_from_sections(patch_git_sections(diff_text))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TransferKind {
    Rename,
    Copy,
}

struct PatchSection {
    paths: (Option<OsString>, Option<OsString>),
    transition: Option<(TransferKind, OsString, OsString)>,
}

fn paths_from_sections(sections: Vec<PatchSection>) -> BTreeSet<OsString> {
    let mut paths = BTreeSet::new();
    for section in sections {
        if let Some((_, old, new)) = section.transition {
            paths.extend([old, new]);
        } else {
            paths.extend([section.paths.0, section.paths.1].into_iter().flatten());
        }
    }
    paths
}

fn patch_git_sections(diff: &str) -> Vec<PatchSection> {
    let mut sections = Vec::new();
    let mut lines = diff.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(header) = line.strip_prefix("diff --git ") else {
            continue;
        };
        let mut old_transfer = None;
        let mut new_transfer = None;
        let mut unified_paths = None;
        while let Some(&next) = lines.peek() {
            if let Some((kind, path)) = next
                .strip_prefix("rename from ")
                .map(|path| (TransferKind::Rename, path))
                .or_else(|| next.strip_prefix("copy from ").map(|path| (TransferKind::Copy, path)))
            {
                old_transfer = whole_git_path(path)
                    .and_then(|path| safe_git_path(&path))
                    .map(|path| (kind, path));
            } else if let Some((kind, path)) = next
                .strip_prefix("rename to ")
                .map(|path| (TransferKind::Rename, path))
                .or_else(|| next.strip_prefix("copy to ").map(|path| (TransferKind::Copy, path)))
            {
                new_transfer = whole_git_path(path)
                    .and_then(|path| safe_git_path(&path))
                    .map(|path| (kind, path));
            } else if let Some(old) = next.strip_prefix("--- ") {
                lines.next();
                if let Some(new) = lines.peek().and_then(|next| next.strip_prefix("+++ ")) {
                    unified_paths = Some((unified_git_path(old, b"a/"), unified_git_path(new, b"b/")));
                    lines.next();
                }
                break;
            } else if ![
                "old mode ", "new mode ", "deleted file mode ", "new file mode ",
                "similarity index ", "dissimilarity index ", "index ",
            ]
            .iter()
            .any(|prefix| next.starts_with(prefix))
            {
                break;
            }
            lines.next();
        }

        let transition = old_transfer
            .zip(new_transfer)
            .filter(|((old_kind, _), (new_kind, _))| old_kind == new_kind)
            .map(|((kind, old), (_, new))| (kind, old, new));
        let paths = if transition.is_some() {
            (None, None)
        } else {
            unified_paths.unwrap_or_else(|| {
                parse_diff_git_paths(header)
                    .map(|(old, new)| (header_git_path(&old, b"a/"), header_git_path(&new, b"b/")))
                    .unwrap_or_default()
            })
        };
        sections.push(PatchSection { paths, transition });
    }
    sections
}

pub(crate) fn parse_diff_git_paths(line: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    if line.starts_with('"') {
        let (first, remaining) = c_quoted_git_path(line)?;
        let second = whole_git_path(remaining.strip_prefix(' ')?)?;
        return Some((first, second));
    }

    // Normal Git a/ and b/ paths can contain literal spaces, including " b/".
    // With equal names the midpoint is the only possible delimiter.
    let middle = line.len().saturating_sub(1) / 2;
    if line.as_bytes().get(middle) == Some(&b' ') {
        let (first, second) = line.split_at(middle);
        if first
            .strip_prefix("a/")
            .zip(second.strip_prefix(" b/"))
            .is_some_and(|(first, second)| first == second)
        {
            return Some((first.as_bytes().to_vec(), second.as_bytes()[1..].to_vec()));
        }
    }

    if line.starts_with("a/") {
        let mut boundaries = line.match_indices(" b/").chain(line.match_indices(" \"b/"));
        if let Some((boundary, _)) = boundaries.next()
            && boundaries.next().is_none()
        {
            return Some((
                line.as_bytes()[..boundary].to_vec(),
                whole_git_path(&line[boundary + 1..])?,
            ));
        }
        return None;
    }

    // Retain the simple unprefixed/header-only form without guessing where
    // multiple unquoted whitespace delimiters in it might belong.
    let (first, second) = line.split_once(' ')?;
    if first.is_empty() || second.is_empty() || (!second.starts_with('"') && second.contains(' ')) {
        return None;
    }
    Some((first.as_bytes().to_vec(), whole_git_path(second)?))
}

fn c_quoted_git_path(path: &str) -> Option<(Vec<u8>, &str)> {
    let bytes = path.strip_prefix('"')?.as_bytes();
    let mut cursor = 0;
    while let Some(byte) = bytes.get(cursor) {
        match byte {
            b'"' => {
                return Some((unescape_c_bytes(&path[1..cursor + 1]), &path[cursor + 2..]));
            }
            b'\\' => cursor += 2,
            _ => cursor += 1,
        }
    }
    None
}

fn whole_git_path(path: &str) -> Option<Vec<u8>> {
    if path.starts_with('"') {
        let (path, remaining) = c_quoted_git_path(path)?;
        remaining.is_empty().then_some(path)
    } else {
        (!path.is_empty()).then(|| path.as_bytes().to_vec())
    }
}

fn unified_git_path(path: &str, prefix: &[u8]) -> Option<OsString> {
    if path.starts_with('"') {
        let (path, _) = c_quoted_git_path(path)?;
        header_git_path(&path, prefix)
    } else {
        // Git terminates an unquoted path containing spaces with a tab.
        let path = path.split('\t').next()?;
        header_git_path(path.as_bytes(), prefix)
    }
}

fn header_git_path(path: &[u8], prefix: &[u8]) -> Option<OsString> {
    if path == b"/dev/null" {
        return None;
    }
    safe_git_path(path.strip_prefix(prefix).unwrap_or(path))
}

/// Decode the contents of a Git C-quoted pathname, excluding its surrounding quotes.
pub fn unescape_c_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        if index == bytes.len() {
            out.push(b'\\');
            break;
        }
        let next = bytes[index];
        index += 1;
        match next {
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'a' => out.push(0x07),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            b'\'' => out.push(b'\''),
            b'0'..=b'7' => {
                let mut value = u16::from(next - b'0');
                for _ in 0..2 {
                    if index < bytes.len() && matches!(bytes[index], b'0'..=b'7') {
                        value = value * 8 + u16::from(bytes[index] - b'0');
                        index += 1;
                    } else {
                        break;
                    }
                }
                out.push(u8::try_from(value).unwrap_or(b'?'));
            }
            other => out.push(other),
        }
    }
    out
}

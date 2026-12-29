//! Owns converting between native paths and the path records Git reads or prints.

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::str::Utf8Error;

use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::operations::read::spawn_git_read;
use crate::operations::read::strip_git_line_ending;

/// The top folder of the repository that contains `cwd`.
pub(crate) fn repository_root(cwd: &Path, control: &GitCommandControl) -> Result<PathBuf, String> {
    let root = read_git(cwd, &["rev-parse", "--show-toplevel"], 32 * 1024, control)?;
    Ok(PathBuf::from(strip_git_line_ending(&root)))
}

pub(crate) fn relative_git_path(path: &str) -> Result<String, String> {
    let path = path.replace('\\', "/");
    if path.is_empty()
        || path.contains(['\0', ':', '\n', '\r'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("Git path must be repository-root-relative, without empty, . or .. components".into());
    }
    Ok(path)
}

/// Resolve Git's effective core.ignoreCase using the bounded local read
/// owner. Unset means false; an invalid value is not an unset value.
pub async fn repository_ignore_case(root: PathBuf) -> Result<bool, String> {
    spawn_git_read(move |control| {
        let output = read_git_command(
            &root, &["config", "--bool", "--get", "core.ignoreCase"], 4096, control,
        )?;
        if output.status.success() {
            return match output.stdout.as_slice() {
                b"true\n" | b"true\r\n" => Ok(true),
                b"false\n" | b"false\r\n" => Ok(false),
                _ => Err("invalid Git core.ignoreCase result".into()),
            };
        }
        if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
            return Ok(false);
        }
        Err(format!("cannot resolve Git core.ignoreCase: {}", git_diagnostic(&output.stderr)))
    }).await
}

/// Decode bytes Git printed. On Windows they must be UTF-8.
pub(crate) fn os_string_from_git_bytes(bytes: &[u8]) -> Result<OsString, Utf8Error> {
    std::str::from_utf8(bytes).map(OsString::from)
}

/// The path in one line Git printed: exactly one line ending is removed, since
/// the path itself may end in one. None without a line ending or a path.
pub(crate) fn git_path_line(line: &[u8]) -> Option<&[u8]> {
    let path = line.strip_suffix(b"\n")?;
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    (!path.is_empty()).then_some(path)
}

/// The two path records of a `diff --git` line, without the words before them.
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

/// Decode the contents of a Git C-quoted pathname, excluding its surrounding quotes.
fn unescape_c_bytes(input: &str) -> Vec<u8> {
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

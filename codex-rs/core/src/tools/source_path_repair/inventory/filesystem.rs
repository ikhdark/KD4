use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;

use super::CaseKeys;
use super::DEPTH_LIMIT;
use super::ENTRY_LIMIT;
use super::INVENTORY_LIMIT;
use super::Notes;
use super::PER_FILE_LIMIT;
use super::key;
use super::valid_path;

fn historical(name: &str) -> bool {
    name.split(['-', '_', '.']).any(|part| {
        matches!(
            part,
            "archive"
                | "archives"
                | "rollout"
                | "rollouts"
                | "evidence"
                | "changelog"
                | "changelogs"
        )
    })
}

fn historical_dir(path: &str) -> bool {
    matches!(path,
        ".scratch" | ".codex/sessions" | ".codex/archived_sessions"
            | "docs/archive" | "docs/archives" | "docs/changelogs" | "docs/evidence"
    )
}

pub(in crate::tools::source_path_repair) fn is_historical(path: &str) -> bool {
    let path = key(path);
    for (end, _) in path.match_indices('/') {
        let dir = &path[..end];
        if historical_dir(dir)
            || dir.rsplit('/').next().is_some_and(|part| matches!(
                part, ".local" | "benchmark-results" | "archived_sessions"
            ))
        {
            return true;
        }
    }
    let name = path.rsplit('/').next().unwrap_or(&path);
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    // Naming conventions apply to prose and record formats, not executable
    // or configuration sources. A live module may implement archive handling.
    matches!(ext, "" | "md" | "mdx" | "markdown" | "rst" | "adoc" | "txt"
        | "log" | "jsonl" | "csv" | "tsv")
        && historical(name)
}

pub(super) fn pruned(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | ".local"
            | ".venv"
            | "node_modules"
            | "third_party"
            | "vendor"
            | "target"
            | "dist"
            | "coverage"
            | "__pycache__"
            | ".ruff_cache"
            | ".pytest_cache"
            | "benchmark-results"
            | "archived_sessions"
    ) || historical_dir(path)
}

pub(super) fn eligible(path: &str) -> bool {
    let path = key(path);
    // Probe contracts identify the old spelling intentionally; they are not
    // live consumers of that path and are checked separately at completion.
    if path == super::super::completion::MANIFEST {
        return false;
    }
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    let mut dirs_end = 0;
    for dir in dirs.split('/').filter(|part| !part.is_empty()) {
        dirs_end += dir.len();
        if pruned(&dirs[..dirs_end]) {
            return false;
        }
        dirs_end += 1;
    }
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if is_historical(&path) {
        return false;
    }
    !matches!(name, "package-lock.json" | "npm-shrinkwrap.json")
        && (matches!(
            name,
            "justfile"
                | "makefile"
                | "dockerfile"
                | "gemfile"
                | "procfile"
                | "readme"
                | "license"
                | "build"
                | "workspace"
                | "module"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
                | ".npmrc"
                | ".prettierrc"
                | ".prettierignore"
        ) || matches!(
            ext,
            "md" | "mdx"
                | "markdown"
                | "rst"
                | "adoc"
                | "txt"
                | "html"
                | "htm"
                | "xml"
                | "rs"
                | "py"
                | "ps1"
                | "psm1"
                | "psd1"
                | "cmd"
                | "bat"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "json"
                | "jsonc"
                | "jsonl"
                | "toml"
                | "yaml"
                | "yml"
                | "ini"
                | "cfg"
                | "conf"
                | "props"
                | "targets"
                | "csproj"
                | "sln"
                | "cs"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "go"
                | "java"
                | "rb"
                | "php"
                | "swift"
                | "kt"
                | "gradle"
                | "bazel"
                | "bzl"
                | "cmake"
                | "proto"
                | "sql"
                | "lark"
                | "codexpolicy"
        ))
}

pub(in crate::tools::source_path_repair) fn reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn guarded_metadata(root: &Path, path: &str) -> std::io::Result<fs::Metadata> {
    let mut current = root.to_path_buf();
    let mut metadata = fs::symlink_metadata(&current)?;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if reparse(&metadata) || !metadata.is_dir() {
            return Err(std::io::Error::other(
                "non-ordinary directory in inventory path",
            ));
        }
        current.push(part);
        metadata = fs::symlink_metadata(&current)?;
    }
    Ok(metadata)
}

#[derive(Default)]
pub(super) struct Inventory {
    pub(super) files: BTreeSet<String>,
    pub(super) all_entries: BTreeSet<String>,
    pub(super) directories: BTreeSet<String>,
    pub(super) ignored: BTreeSet<String>,
}

pub(super) fn inventory(root: &Path, prefix: &str, notes: &mut Notes) -> Inventory {
    let case = CaseKeys::new(root);
    let mut census = Inventory::default();
    let mut dirs = vec![prefix.to_owned()];
    let mut entries = 0;
    let mut keys = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        let Ok(metadata) = guarded_metadata(root, &dir) else {
            notes.gap(&dir, "cannot inspect directory");
            continue;
        };
        if !metadata.is_dir() || reparse(&metadata) {
            notes.gap(&dir, "directory is not ordinary; not followed");
            continue;
        }
        let children = match fs::read_dir(root.join(&dir)) {
            Ok(children) => children,
            Err(error) => {
                notes.gap(&dir, &format!("cannot enumerate directory: {error}"));
                continue;
            }
        };
        let mut names = BTreeSet::new();
        let mut exhausted = false;
        for child in children {
            entries += 1;
            if entries > ENTRY_LIMIT {
                notes.gap(&dir, &format!("directory-entry limit {ENTRY_LIMIT} reached; remaining inventory not enumerated"));
                exhausted = true;
                break;
            }
            match child {
                Ok(child) => match child.file_name().into_string() {
                    Ok(name) => {
                        names.insert(name);
                    }
                    Err(_) => notes.gap(&dir, "non-Unicode name not inspected"),
                },
                Err(error) => {
                    notes.gap(&dir, &format!("directory entry could not be read: {error}"))
                }
            }
        }
        // A directory replaced by a link during enumeration must not authorize
        // examining children from that enumeration.
        if !guarded_metadata(root, &dir).is_ok_and(|meta| meta.is_dir() && !reparse(&meta)) {
            notes.gap(&dir, "directory changed while enumerating");
            continue;
        }
        let mut nested = Vec::new();
        for name in names {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let normalized = case.path(&path);
            census.all_entries.insert(normalized.clone());
            if pruned(&key(&path)) {
                census.ignored.insert(normalized);
                continue;
            }
            if !valid_path(&path) {
                notes.gap(&path, "non-portable inventory path");
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(root.join(&path)) else {
                notes.gap(&path, "cannot inspect inventory entry");
                continue;
            };
            if reparse(&metadata) {
                notes.gap(
                    &path,
                    "reparse point not followed; reference coverage unknown",
                );
            } else if metadata.is_dir() {
                census.directories.insert(normalized.clone());
                if path.bytes().filter(|byte| *byte == b'/').count() >= DEPTH_LIMIT {
                    notes.gap(
                        &path,
                        &format!("directory depth limit {DEPTH_LIMIT} reached"),
                    );
                } else {
                    nested.push(path);
                }
            } else if eligible(&path) {
                if !metadata.is_file() {
                    notes.gap(&path, "eligible entry is not an ordinary file");
                } else if census.files.len() == INVENTORY_LIMIT {
                    notes.gap(&path, &format!("eligible-file limit {INVENTORY_LIMIT} reached; remaining inventory not enumerated"));
                    return census;
                } else if !keys.insert(normalized) {
                    notes.gap(&path, "ambiguous case-equivalent inventory name");
                } else {
                    census.files.insert(path);
                }
            }
        }
        if exhausted {
            break;
        }
        dirs.extend(nested.into_iter().rev());
    }
    census
}

pub(super) fn open_ordinary_file(
    root: &Path,
    path: &str,
    limit: usize,
) -> std::io::Result<(fs::File, fs::Metadata)> {
    let metadata = guarded_metadata(root, path)?;
    if !metadata.is_file() || reparse(&metadata) {
        return Err(std::io::Error::other("not an ordinary file"));
    }
    if metadata.len() > limit as u64 {
        return Err(std::io::Error::other(format!(
            "file exceeds per-file or remaining byte budget ({limit} bytes)"
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(root.join(path))?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || reparse(&opened)
        || !guarded_metadata(root, path).is_ok_and(|meta| meta.is_file() && !reparse(&meta))
    {
        return Err(std::io::Error::other(
            "file changed or became a reparse point",
        ));
    }
    Ok((file, metadata))
}

pub(super) fn read(root: &Path, path: &str, remaining: &mut usize, notes: &mut Notes) -> Option<Vec<u8>> {
    let result = (|| -> std::io::Result<_> {
        let limit = PER_FILE_LIMIT.min(*remaining);
        let (file, metadata) = open_ordinary_file(root, path, limit)?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        *remaining = remaining.saturating_sub(bytes.len());
        if bytes.len() > limit {
            return Err(std::io::Error::other("file grew beyond the byte budget"));
        }
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            notes.gap(path, &format!("eligible bytes not read: {error}"));
            None
        }
    }
}

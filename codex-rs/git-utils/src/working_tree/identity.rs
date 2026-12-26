//! Bounded file and nested checkout identities for working-tree observations.

use std::io::{ErrorKind, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::hex;
use crate::historical::{git_diagnostic, read_git, read_git_command, valid_oid};
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;

const INVALID_EMBEDDED_HEAD: &str = "invalid embedded repository HEAD";

pub(super) fn validate_observed_name(name: &str) -> Result<(), String> {
    // Git output already uses '/' on Windows. Never reinterpret a native
    // separator, drive/stream name or traversal as another candidate.
    if name.contains(['\\', ':', '\0'])
        || name.split('/').any(|part| {
            matches!(part, "" | "." | "..") || part.eq_ignore_ascii_case(".git")
        })
    {
        return Err("invalid repository-relative working-tree path".into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservedPath {
    File,
    Gitlink,
    EmbeddedRepository,
}

pub(super) fn nested_checkout_identity(
    path: &Path,
    kind: ObservedPath,
    control: &GitCommandControl,
) -> Result<String, String> {
    let missing = if kind == ObservedPath::Gitlink {
        "uninitialized_gitlink"
    } else {
        "missing_embedded_repository"
    };
    // Never use a linked replacement directory as the cwd of a Git child.
    let _directories = match codex_file_system::lock_directory_chain(path) {
        Ok(directories) => directories,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(missing.into());
        }
        Err(error) => return Err(error.to_string()),
    };
    let marker = path.join(".git");
    let _marker_guard = match marker.symlink_metadata() {
        Ok(metadata) if is_redirect(&metadata) => {
            return Err(format!("Git link marker redirects at {}", marker.display()));
        }
        Ok(metadata) if metadata.is_dir() => {
            codex_file_system::lock_directory_chain(&marker).map_err(|error| error.to_string())?
        }
        Ok(_) => vec![
            codex_file_system::open_regular_file_no_follow(&marker)
                .map_err(|error| error.to_string())?,
        ],
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(missing.into());
        }
        Err(error) => return Err(format!("cannot observe {}: {error}", marker.display())),
    };
    if kind == ObservedPath::Gitlink {
        return read_git(path, &["rev-parse", "--verify", "HEAD"], 1024, control);
    }
    // Let ordinary discovery apply safe.directory to a nested repository
    // before naming its Git dir explicitly. Then anchor HEAD resolution to
    // the marker so a removed embedded repository cannot use the outer HEAD.
    let discovered = repository_root(path, control)?;
    if discovered.canonicalize().map_err(|error| error.to_string())? != path {
        return Err("embedded repository discovery resolved a different worktree".into());
    }
    let head = read_git_command(
        path,
        &["--git-dir=.git", "rev-parse", "--verify", "--quiet", "HEAD"],
        1024,
        control,
    )?;
    if head.status.success() {
        let oid = std::str::from_utf8(&head.stdout)
            .map_err(|_| INVALID_EMBEDDED_HEAD)?
            .trim();
        if !valid_oid(oid) {
            return Err(INVALID_EMBEDDED_HEAD.into());
        }
        return Ok(format!("embedded_repository:head:{oid}"));
    }
    if head.status.code() != Some(1) {
        return Err(format!(
            "cannot resolve embedded repository HEAD: {}",
            git_diagnostic(&head.stderr)
        ));
    }
    let branch = read_git(
        path,
        &["--git-dir=.git", "symbolic-ref", "--quiet", "HEAD"],
        32 * 1024,
        control,
    )?;
    Ok(format!(
        "embedded_repository:unborn:{}",
        branch.trim_end_matches(['\r', '\n'])
    ))
}

pub(super) enum FileIdentity {
    Missing,
    Raw { hash: String, executable: bool },
    NonRegular(String),
    Skipped,
}

fn is_redirect(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn file_identity(
    path: &Path,
    budget: &mut u64,
    ownership_root: Option<&Path>,
) -> Result<FileIdentity, String> {
    if ownership_root.is_none() {
        // Regular files are the common full-state case. Their native opener
        // already pins and checks the whole directory chain. Classify links,
        // directories or other refusals under a separate pinned lookup.
        match codex_file_system::open_regular_file_no_follow(path) {
            Ok(file) => return hash_regular_file(file, path, budget),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(FileIdentity::Missing),
            Err(_) => {}
        }
    }
    let parent = path.parent().ok_or(super::INVALID_WORKING_TREE_PATH)?;
    let _directories = match codex_file_system::lock_directory_chain(parent) {
        Ok(directories) => directories,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(FileIdentity::Missing),
        Err(error) if ownership_root.is_some() && error.kind() == ErrorKind::PermissionDenied => {
            return Ok(FileIdentity::Skipped);
        }
        Err(error) => return Err(error.to_string()),
    };
    if let Some(root) = ownership_root {
        for directory in parent.ancestors().take_while(|directory| *directory != root) {
            match directory.join(".git").symlink_metadata() {
                Ok(_) => return Ok(FileIdentity::Skipped),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(FileIdentity::Missing),
        Err(error) => return Err(format!("cannot observe {}: {error}", path.display())),
    };
    if ownership_root.is_some() && (!metadata.is_file() || is_redirect(&metadata)) {
        return Ok(FileIdentity::Skipped);
    }
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_err(|error| error.to_string())?;
        return Ok(FileIdentity::NonRegular(format!(
            "symlink:{}",
            hex(Sha256::digest(target.as_os_str().as_encoded_bytes()))
        )));
    }
    if is_redirect(&metadata) {
        return Err(format!(
            "working-tree observation refuses reparse point {}",
            path.display()
        ));
    }
    if metadata.is_dir() {
        return Ok(FileIdentity::NonRegular("directory".into()));
    }
    if !metadata.is_file() {
        return Err(unsupported_path_kind(path));
    }
    let file =
        codex_file_system::open_regular_file_no_follow(path).map_err(|error| error.to_string())?;
    if ownership_root.is_some()
        && codex_file_system::resolved_file_path(&file).map_err(|error| error.to_string())? != path
    {
        // A rename source can still resolve through a case alias to the
        // destination on Windows. Do not claim that either spelling is absent.
        return Ok(FileIdentity::Skipped);
    }
    hash_regular_file(file, path, budget)
}

fn hash_regular_file(
    file: std::fs::File,
    path: &Path,
    budget: &mut u64,
) -> Result<FileIdentity, String> {
    let limit = (*budget).min(8 * 1024 * 1024);
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > limit {
        return Err(capture_too_large(path));
    }
    let mut bytes = Vec::new();
    let read = file.take(limit + 1).read_to_end(&mut bytes);
    // An unsuccessful ownership hash may be followed by other candidates.
    // Charge bytes actually read even when this file won't provide a hint.
    *budget = budget.saturating_sub(bytes.len() as u64);
    read.map_err(|error| error.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("working-tree file grew beyond capture limit".into());
    }
    Ok(FileIdentity::Raw {
        hash: hex(Sha256::digest(&bytes)),
        executable: crate::historical::worktree_is_executable(&metadata),
    })
}

fn unsupported_path_kind(path: &Path) -> String {
    format!("unsupported non-file working-tree path {}; no complete working-tree observation", path.display())
}

fn capture_too_large(path: &Path) -> String {
    format!("working-tree capture exceeds 8 MiB/file or 64 MiB total at {}; no complete working-tree observation", path.display())
}

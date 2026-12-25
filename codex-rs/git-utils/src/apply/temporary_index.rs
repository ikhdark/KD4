//! Materialize selected worktree paths in a private index for three-way apply.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use super::apply_git_command;
use super::git_output_error;
use super::git_path_from_line;
use super::run_git_output_os;
use crate::git_path::os_string_from_git_bytes;
use crate::operations::DEFAULT_GIT_OUTPUT_LIMIT;
use crate::operations::GitCommandControl;

pub(super) fn prepare_temporary_index(
    git_root: &Path,
    paths: &BTreeSet<OsString>,
    git_cfg: &[String],
    control: &GitCommandControl,
) -> io::Result<(tempfile::TempDir, [(OsString, OsString); 2])> {
    let index_dir = tempfile::tempdir()?;
    let temporary_index = index_dir.path().join("index");
    let source_index = resolve_index_path(git_root, control)?;
    if source_index.is_file() {
        std::fs::copy(&source_index, &temporary_index)?;
    }

    let git_env = [
        (OsString::from("GIT_INDEX_FILE"), temporary_index.into_os_string()),
        (OsString::from("GIT_LITERAL_PATHSPECS"), OsString::from("1")),
    ];
    materialize_worktree_in_temporary_index(git_root, git_cfg, paths, &git_env, control)?;
    Ok((index_dir, git_env))
}

enum WorktreePath {
    File,
    Directory,
    Absent,
}

fn worktree_path(git_root: &Path, path: &OsStr) -> io::Result<WorktreePath> {
    let mut current = git_root.to_path_buf();
    let mut components = Path::new(path).components().peekable();
    while let Some(component) = components.next() {
        current.push(component);
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
                return Ok(WorktreePath::Absent);
            }
            Err(error) => return Err(error),
        };
        if components.peek().is_some() {
            // Don't look beyond a leading symlink or other non-directory.
            if !metadata.is_dir() {
                return Ok(WorktreePath::Absent);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const REPARSE_POINT: u32 = 0x400;
                if metadata.file_attributes() & REPARSE_POINT != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "cannot prepare a Git patch through a reparse-point directory",
                    ));
                }
            }
        } else if metadata.is_dir() {
            return Ok(WorktreePath::Directory);
        } else if metadata.is_file() || metadata.is_symlink() {
            return Ok(WorktreePath::File);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported working tree path: {}", current.display()),
            ));
        }
    }
    Ok(WorktreePath::Absent)
}

fn materialize_worktree_in_temporary_index(
    git_root: &Path,
    git_cfg: &[String],
    paths: &BTreeSet<OsString>,
    env: &[(OsString, OsString)],
    control: &GitCommandControl,
) -> io::Result<()> {
    let mut remove = Vec::new();
    let mut update = Vec::new();
    let mut exact_files = BTreeSet::new();
    for path in paths {
        control.check()?;
        match worktree_path(git_root, path)? {
            WorktreePath::File => {
                push_index_input(&mut update, path)?;
                exact_files.insert(path.clone());
            }
            // Never recursively stage a directory at a selected file path.
            WorktreePath::Absent | WorktreePath::Directory => push_index_input(&mut remove, path)?,
        }
    }
    let (indexed, gitlinks) = exact_index_paths(git_root, git_cfg, paths, env, control)?;
    if !gitlinks.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "gitlink patches are not supported by worktree-only apply",
        ));
    }
    let mut selected_stage_zero = Vec::new();
    for path in indexed.intersection(&exact_files) {
        push_index_input(&mut selected_stage_zero, path)?;
    }
    for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
        update_temporary_index(git_root, git_cfg, env, &[flag], &selected_stage_zero, control)?;
    }

    // Remove missing entries to prevent Git from recreating a preimage
    // during --check. --replace resolves obsolete ancestors/descendants of
    // selected files, exclusively inside this private index.
    update_temporary_index(
        git_root, git_cfg, env, &["--force-remove"], &remove, control,
    )?;
    // Hash/index the actual working paths directly. Adding a stage-zero
    // entry replaces selected unmerged stages and records the relevant stat
    // data without relying on a combined diff or a whole-index refresh.
    update_temporary_index(
        git_root, git_cfg, env, &["--add", "--remove", "--replace"], &update,
        control,
    )
}

fn push_index_input(input: &mut Vec<u8>, path: &OsStr) -> io::Result<()> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_bytes()
    };
    #[cfg(not(unix))]
    let bytes = path.as_encoded_bytes();
    if input.len().saturating_add(bytes.len()).saturating_add(1) > DEFAULT_GIT_OUTPUT_LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Git patch path inventory is too large"));
    }
    input.extend_from_slice(bytes);
    input.push(0);
    Ok(())
}

fn update_temporary_index(
    git_root: &Path,
    git_cfg: &[String],
    env: &[(OsString, OsString)],
    flags: &[&str],
    input: &[u8],
    control: &GitCommandControl,
) -> io::Result<()> {
    if input.is_empty() {
        return Ok(());
    }
    let mut args = vec![OsString::from("update-index")];
    args.extend(flags.iter().copied().map(OsString::from));
    args.extend(["-z", "--stdin"].map(OsString::from));
    let output = run_git_output_os(git_root, git_cfg, &args, env, Some(input), control)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(git_output_error("materialize working tree in the temporary git index", &output))
    }
}

fn exact_index_paths(
    git_root: &Path,
    git_cfg: &[String],
    selected: &BTreeSet<OsString>,
    env: &[(OsString, OsString)],
    control: &GitCommandControl,
) -> io::Result<(BTreeSet<OsString>, BTreeSet<OsString>)> {
    // Bound this argv-only lookup conservatively for Windows and POSIX.
    const PATH_ARG_BUDGET: usize = 16 * 1024;
    let mut indexed = BTreeSet::new();
    let mut gitlinks = BTreeSet::new();
    let args_overhead = git_cfg.iter().fold(0_usize, |total, arg| {
        total.saturating_add(arg.len().saturating_mul(2).saturating_add(3))
    });
    let path_arg_budget = PATH_ARG_BUDGET.saturating_sub(args_overhead);
    let mut paths = selected.iter().peekable();
    while paths.peek().is_some() {
        let mut args = ["ls-files", "--stage", "-z", "--"].map(OsString::from).to_vec();
        let mut budget = path_arg_budget;
        while let Some(path) = paths.peek() {
            let cost = path.as_encoded_bytes().len().saturating_mul(2).saturating_add(3);
            if cost > path_arg_budget {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Git directory path exceeds the argument budget",
                ));
            }
            if cost > budget {
                break;
            }
            budget -= cost;
            args.push((*path).clone());
            paths.next();
        }
        let output = run_git_output_os(git_root, git_cfg, &args, env, None, control)?;
        if !output.status.success() {
            return Err(git_output_error("inspect temporary git index", &output));
        }
        for entry in output.stdout.split(|byte| *byte == 0) {
            let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
                continue;
            };
            // An entry without an exact name is not one of the selected paths.
            let Ok(path) = os_string_from_git_bytes(&entry[tab + 1..]) else {
                continue;
            };
            if selected.contains(&path) {
                if entry[..tab].starts_with(b"160000 ") {
                    gitlinks.insert(path);
                } else if entry[..tab].ends_with(b" 0") {
                    indexed.insert(path);
                }
            }
        }
    }
    Ok((indexed, gitlinks))
}

fn resolve_index_path(git_root: &Path, control: &GitCommandControl) -> io::Result<PathBuf> {
    let mut command = apply_git_command(git_root);
    command.args(["rev-parse", "--git-path", "index"]);
    let output = crate::operations::run_git_output(command, DEFAULT_GIT_OUTPUT_LIMIT, control)?;
    if !output.status.success() {
        return Err(git_output_error("resolve git index", &output));
    }
    let path = git_path_from_line(&output.stdout)?;
    Ok(if path.is_absolute() { path } else { git_root.join(path) })
}

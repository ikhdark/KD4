//! Helpers for applying unified diffs using the system `git` binary.
//!
//! The entry point is [`apply_git_patch`], which writes a diff to a temporary
//! file, shells out to `git apply` with the right flags, and then parses the
//! command’s output into structured details. Callers can opt into dry-run
//! mode via [`ApplyGitRequest::preflight`] and inspect the resulting paths to
//! learn what would change before applying for real.

use regex::Regex;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;

use crate::DISABLED_HOOKS_PATH;
use crate::historical::GIT_ROUTING_ENV;
use crate::historical::git_diagnostic;
use crate::operations::DEFAULT_GIT_OUTPUT_LIMIT;
use crate::operations::GitCommandControl;

/// Parameters for invoking [`apply_git_patch`].
#[derive(Debug, Clone)]
pub struct ApplyGitRequest {
    pub cwd: PathBuf,
    pub diff: String,
    pub revert: bool,
    pub preflight: bool,
}

/// Result of running [`apply_git_patch`], including paths from the patch and Git diagnostics.
#[derive(Debug, Clone)]
pub struct ApplyGitResult {
    pub exit_code: i32,
    pub applied_paths: Vec<String>,
    pub skipped_paths: Vec<String>,
    pub conflicted_paths: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    pub cmd_for_log: String,
}

/// Apply a unified diff to the target repository by shelling out to `git apply`.
///
/// Patch application uses a private index so successful changes remain unstaged and the caller's
/// existing staged/unstaged separation is preserved. When [`ApplyGitRequest::preflight`] is
/// `true`, the same three-way/index state is checked without modifying the working tree.
pub fn apply_git_patch(req: &ApplyGitRequest) -> io::Result<ApplyGitResult> {
    apply_git_patch_inner(req, &GitCommandControl::new())
}

/// Cancel contained Git work if the async caller is dropped. Cancellation is
/// not rollback: a final apply can already have changed some working files.
pub async fn apply_git_patch_async(req: ApplyGitRequest) -> io::Result<ApplyGitResult> {
    struct CancelOnDrop(GitCommandControl);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let control = GitCommandControl::new();
    let _cancellation = CancelOnDrop(control.clone());
    tokio::task::spawn_blocking(move || apply_git_patch_inner(&req, &control))
        .await.map_err(io::Error::other)?
}

fn apply_git_patch_inner(req: &ApplyGitRequest, control: &GitCommandControl) -> io::Result<ApplyGitResult> {
    let git_root = resolve_git_root(&req.cwd, control)?;
    if patch_has_gitlink_mode(&req.diff) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "gitlink patches are not supported by worktree-only apply",
        ));
    }

    // Write unified diff into a temporary file
    let (tmpdir, patch_path) = write_temp_patch(&req.diff)?;
    // Keep tmpdir alive until function end to ensure the file exists
    let _guard = tmpdir;

    // Optional: additional git config via env knob (defaults OFF)
    let mut cfg_parts: Vec<String> = Vec::new();
    if let Ok(cfg) = std::env::var("CODEX_APPLY_GIT_CFG") {
        for pair in cfg.split(',') {
            let p = pair.trim();
            if p.is_empty() || !p.contains('=') {
                continue;
            }
            cfg_parts.push("-c".into());
            cfg_parts.push(p.to_string());
        }
    }
    cfg_parts.extend([
        "-c".to_string(),
        format!("core.hooksPath={DISABLED_HOOKS_PATH}"),
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
        // A private index must not publish split-index files to the real Git directory.
        "-c".to_string(),
        "core.splitIndex=false".to_string(),
    ]);

    let paths = collect_patch_paths(
        &git_root, &patch_path, &req.diff, req.revert, &cfg_parts, control,
    )?;

    // --3way implies --index. Prepare only the patch's paths in a private
    // index, leaving the user's staged and unmerged entries untouched.
    let (_index_dir, git_env) =
        prepare_temporary_index(&git_root, &paths.prepare, &cfg_parts, control)?;

    let mut args = vec![OsString::from("apply"), OsString::from("--3way")];
    if req.preflight {
        args.push("--check".into());
    }
    if req.revert {
        args.push("-R".into());
    }
    args.push(patch_path.into_os_string());

    let cmd_for_log = render_command_for_log(&git_root, &cfg_parts, &args);
    let output = run_git_output_os(&git_root, &cfg_parts, &args, &git_env, None, control)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let (mut applied_paths, mut skipped_paths, mut conflicted_paths) =
        parse_git_apply_output(&stdout, &stderr);
    // Git emits raw single-quoted paths here, so a filename can span lines.
    // Bind a complete narration record to the machine-readable path inventory.
    extend_manifest_conflicts(&stderr, &paths.prepare, &mut conflicted_paths);
    let code = output.status.code().unwrap_or(-1);
    // Git's --3way --check performs the in-core merge but skips the
    // write-out phase that normally turns recorded conflicts into failure.
    let exit_code = if req.preflight && code == 0 && !conflicted_paths.is_empty() {
        1
    } else {
        code
    };
    if exit_code != 0 {
        // A clean in-memory merge is narrated before the write phase, which
        // may not run at all on failure. Do not certify those paths as written.
        applied_paths.clear();
    }
    if exit_code == 0
        && let Some(changed) = paths.changed
    {
        // Direct application (including fallback) can succeed without a
        // path-specific success line. Only use the manifest for success,
        // not to guess which paths were written in a partial failure.
        let mut applied = changed
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<BTreeSet<_>>();
        skipped_paths.retain(|path| !applied.contains(path));
        for path in &conflicted_paths {
            applied.remove(path);
        }
        applied_paths = applied.into_iter().collect();
    }

    skipped_paths.retain(|path| !conflicted_paths.contains(path));
    Ok(ApplyGitResult {
        exit_code,
        applied_paths,
        skipped_paths,
        conflicted_paths,
        stdout,
        stderr,
        cmd_for_log,
    })
}

fn patch_has_gitlink_mode(diff: &str) -> bool {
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

fn extend_manifest_conflicts(stderr: &str, paths: &BTreeSet<OsString>, conflicted: &mut Vec<String>) {
    if !paths.iter().any(|path| path.as_encoded_bytes().contains(&b'\n')) {
        return;
    }
    let mut extra = BTreeSet::new();
    let mut offset = 0;
    for line in stderr.split_inclusive('\n') {
        if let Some(tail) = stderr[offset..].strip_prefix("Applied patch to '") {
            // Most records fit a single line. The manifest, not a newline,
            // determines where a raw pathname ends.
            for raw in paths.iter().filter(|path| path.as_encoded_bytes().contains(&b'\n')) {
                let path = raw.to_string_lossy();
                if tail.strip_prefix(path.as_ref()).is_some_and(|rest| {
                    rest.starts_with("' with conflicts.\n")
                        || rest.starts_with("' with conflicts.\r\n")
                        || rest == "' with conflicts."
                }) {
                    extra.insert(path.into_owned());
                }
            }
        }
        offset += line.len();
    }
    if !extra.is_empty() {
        conflicted.extend(extra);
        conflicted.sort_unstable();
        conflicted.dedup();
    }
}

fn resolve_git_root(cwd: &Path, control: &GitCommandControl) -> io::Result<PathBuf> {
    let mut command = apply_git_command(cwd);
    command.args(["rev-parse", "--show-toplevel"]);
    let output = crate::operations::run_git_output(command, DEFAULT_GIT_OUTPUT_LIMIT, control)?;
    if !output.status.success() {
        return Err(git_output_error("resolve git repository", &output));
    }
    git_path_from_line(&output.stdout)
}

fn write_temp_patch(diff: &str) -> io::Result<(tempfile::TempDir, PathBuf)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("patch.diff");
    std::fs::write(&path, diff)?;
    Ok((dir, path))
}

fn apply_git_command(cwd: &Path) -> std::process::Command {
    let mut command = std::process::Command::new(crate::git_executable());
    for &name in GIT_ROUTING_ENV {
        command.env_remove(name);
    }
    for name in ["GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"] {
        command.env_remove(name);
    }
    // The command's diagnostics are also the input to the outcome parser.
    command.env("LC_ALL", "C").current_dir(cwd);
    command
}

fn run_git_output_os(
    cwd: &Path,
    git_cfg: &[String],
    args: &[OsString],
    env: &[(OsString, OsString)],
    input: Option<&[u8]>,
    control: &GitCommandControl,
) -> io::Result<std::process::Output> {
    let mut command = apply_git_command(cwd);
    command.args(git_cfg).args(args).envs(env.iter().cloned());
    crate::operations::run_git_output_with_input(command, DEFAULT_GIT_OUTPUT_LIMIT, control, input)
}

fn prepare_temporary_index(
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

struct PatchPaths {
    prepare: BTreeSet<OsString>,
    changed: Option<BTreeSet<OsString>>,
}

fn collect_patch_paths(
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
            let path = os_string_from_git_path_bytes(entry[tab + 1..].to_vec());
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

fn git_output_error(action: &str, output: &std::process::Output) -> io::Error {
    let code = output.status.code().unwrap_or(-1);
    let stderr = git_diagnostic(&output.stderr);
    let stdout = git_diagnostic(&output.stdout);
    let diagnostic = match (stderr.is_empty(), stdout.is_empty()) {
        (false, false) => format!("{stderr}\n{stdout}"),
        (false, true) => stderr,
        (true, _) => stdout,
    };
    io::Error::other(format!("failed to {action} (exit {code}): {diagnostic}"))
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

fn git_path_from_line(bytes: &[u8]) -> io::Result<PathBuf> {
    #[cfg(windows)]
    let path = bytes.strip_suffix(b"\r\n").or_else(|| bytes.strip_suffix(b"\n"));
    #[cfg(not(windows))]
    let path = bytes.strip_suffix(b"\n");
    path.filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(os_string_from_git_path_bytes(path.to_vec())))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "expected a Git pathname line"))
}

fn quote_shell(s: &str) -> String {
    let simple = s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.:/@%+".contains(c));
    if simple {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn render_command_for_log(cwd: &Path, git_cfg: &[String], args: &[OsString]) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push("git".to_string());
    for a in git_cfg {
        parts.push(quote_shell(a));
    }
    for a in args {
        parts.push(quote_shell(&a.to_string_lossy()));
    }
    format!(
        "(cd {} && {})",
        quote_shell(&cwd.display().to_string()),
        parts.join(" ")
    )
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

fn unescape_c_string(input: &str) -> String {
    String::from_utf8_lossy(&unescape_c_bytes(input)).into_owned()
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

#[cfg(unix)]
fn os_string_from_git_path_bytes(bytes: Vec<u8>) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes)
}

#[cfg(not(unix))]
fn os_string_from_git_path_bytes(bytes: Vec<u8>) -> OsString {
    OsString::from(String::from_utf8_lossy(&bytes).into_owned())
}

// ============ Parser ported from VS Code (TS) ============

/// Parse `git apply` output into applied/skipped/conflicted path groupings.
pub fn parse_git_apply_output(
    stdout: &str,
    stderr: &str,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut applied = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    let mut conflicted = BTreeSet::new();

    fn path_from_capture(captures: regex::Captures<'_>) -> Option<String> {
        let raw = captures.name("path")?.as_str();
        let path = if let Some(quoted) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            // Git's narration uses a raw pathname within single quotes.
            quoted.to_owned()
        } else if let Some(quoted) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            unescape_c_string(quoted)
        } else {
            raw.to_owned()
        };
        (!path.is_empty()).then_some(path)
    }

    static APPLIED_CLEAN: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^Applied patch(?: to)?\\s+(?P<path>.+?)\\s+cleanly\\.?$"));
    static APPLIED_CONFLICTS: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^Applied patch(?: to)?\\s+(?P<path>.+?)\\s+with conflicts\\.?$")
    });
    static APPLYING_WITH_REJECTS: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^Applying patch\\s+(?P<path>.+?)\\s+with\\s+\\d+\\s+rejects?\\.{0,3}$")
    });
    static UNMERGED_LINE: LazyLock<Regex> = LazyLock::new(|| regex_ci("^U\\s+(?P<path>.+)$"));
    static PATCH_FAILED: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+patch failed:\\s+(?P<path>.+?):\\d+$"));
    static DOES_NOT_APPLY: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+patch does not apply$"));
    static INDEX_MISMATCH: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+does not match index\\b"));
    static NOT_IN_INDEX: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+(?P<path>.+?):\\s+does not exist in index\\b"));
    static ALREADY_EXISTS_WT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+(?P<path>.+?)\\s+already exists in (?:the )?working directory\\b")
    });
    static FILE_EXISTS: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^error:\\s+patch failed:\\s+(?P<path>.+?)\\s+File exists"));
    static RENAMED_DELETED: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+path\\s+(?P<path>.+?)\\s+has been renamed\\/deleted")
    });
    static CANNOT_APPLY_BINARY: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^error:\\s+cannot apply binary patch to\\s+(?P<path>.+?)\\s+without full index line$",
        )
    });
    static BINARY_DOES_NOT_APPLY: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+binary patch does not apply to\\s+(?P<path>.+?)$")
    });
    static BINARY_INCORRECT_RESULT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^error:\\s+binary patch to\\s+(?P<path>.+?)\\s+creates incorrect result\\b",
        )
    });
    static CANNOT_READ_CURRENT: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci("^error:\\s+cannot read the current contents of\\s+(?P<path>.+?)$")
    });
    static SKIPPED_PATCH: LazyLock<Regex> =
        LazyLock::new(|| regex_ci("^Skipped patch\\s+(?P<path>.+?)\\.$"));
    static CANNOT_MERGE_BINARY_WARN: LazyLock<Regex> = LazyLock::new(|| {
        regex_ci(
            "^warning:\\s*Cannot merge binary files:\\s+(?P<path>.+?)\\s+\\(ours\\s+vs\\.\\s+theirs\\)",
        )
    });

    for raw_line in stdout.lines().chain(stderr.lines()) {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(path) = APPLIED_CLEAN.captures(line).and_then(path_from_capture) {
            applied.insert(path);
            continue;
        }
        if let Some(path) = APPLIED_CONFLICTS
            .captures(line)
            .or_else(|| APPLYING_WITH_REJECTS.captures(line))
            .or_else(|| UNMERGED_LINE.captures(line))
            .or_else(|| CANNOT_MERGE_BINARY_WARN.captures(line))
            .and_then(path_from_capture)
        {
            conflicted.insert(path);
            continue;
        }
        if let Some(path) = PATCH_FAILED
            .captures(line)
            .or_else(|| DOES_NOT_APPLY.captures(line))
            .or_else(|| INDEX_MISMATCH.captures(line))
            .or_else(|| NOT_IN_INDEX.captures(line))
            .or_else(|| ALREADY_EXISTS_WT.captures(line))
            .or_else(|| FILE_EXISTS.captures(line))
            .or_else(|| RENAMED_DELETED.captures(line))
            .or_else(|| CANNOT_APPLY_BINARY.captures(line))
            .or_else(|| BINARY_DOES_NOT_APPLY.captures(line))
            .or_else(|| BINARY_INCORRECT_RESULT.captures(line))
            .or_else(|| CANNOT_READ_CURRENT.captures(line))
            .or_else(|| SKIPPED_PATCH.captures(line))
            .and_then(path_from_capture)
        {
            skipped.insert(path);
        }
        // Pathless fallback and errors do not establish a per-path outcome.
    }

    // Explicit conflict evidence cannot be demoted by narration for another
    // patch section (including a second section about the same pathname).
    for path in &conflicted {
        applied.remove(path);
        skipped.remove(path);
    }
    for path in &applied {
        skipped.remove(path);
    }

    (
        applied.into_iter().collect(),
        skipped.into_iter().collect(),
        conflicted.into_iter().collect(),
    )
}

fn regex_ci(pat: &str) -> Regex {
    Regex::new(&format!("(?i){pat}")).unwrap_or_else(|e| panic!("invalid regex: {e}"))
}


//! Helpers for applying unified diffs using the system `git` binary.
//!
//! The entry point is [`apply_git_patch_async`], which writes a diff to a temporary
//! file, shells out to `git apply` with the right flags, and then parses the
//! command’s output into structured details. Callers can opt into dry-run
//! mode via [`ApplyGitRequest::preflight`] and inspect the resulting paths to
//! learn what would change before applying for real.

mod apply_output;
mod patch_paths;
mod temporary_index;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use crate::DISABLED_HOOKS_PATH;
use crate::operations::read::git_diagnostic;
use crate::operations::DEFAULT_GIT_OUTPUT_LIMIT;
use crate::operations::GitCommandControl;
use patch_paths::collect_patch_paths;
pub(crate) use patch_paths::parse_diff_git_paths;
use patch_paths::patch_has_gitlink_mode;
pub use patch_paths::unescape_c_bytes;
use temporary_index::prepare_temporary_index;
use apply_output::parse_git_apply_output;

/// Parameters for invoking [`apply_git_patch_async`].
#[derive(Debug, Clone)]
pub struct ApplyGitRequest {
    pub cwd: PathBuf,
    pub diff: String,
    pub revert: bool,
    pub preflight: bool,
}

/// Result of running [`apply_git_patch_async`], including paths from the patch and Git diagnostics.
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
///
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
    crate::operations::configure_git_command(&mut command, cwd);
    // The command's diagnostics are also the input to the outcome parser.
    command.env("LC_ALL", "C");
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

#[cfg(unix)]
fn os_string_from_git_path_bytes(bytes: Vec<u8>) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(bytes)
}

#[cfg(not(unix))]
fn os_string_from_git_path_bytes(bytes: Vec<u8>) -> OsString {
    OsString::from(String::from_utf8_lossy(&bytes).into_owned())
}

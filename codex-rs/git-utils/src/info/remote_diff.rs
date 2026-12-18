use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use futures::stream;
use serde::Deserialize;
use serde::Serialize;
use tokio::time::timeout;

use super::GIT_REMOTE_WORKFLOW_TIMEOUT;
use super::command::GitInspectionOptions;
use super::command::detect_local_fsmonitor_override;
use super::command::run_git_command_with_options;
use super::command::run_git_command_with_timeout;
use super::get_default_branch;
use super::get_git_remotes;
use super::get_git_repo_root;
use super::os_string_from_git_bytes;
use super::parse_git_path_record;
use crate::DISABLED_HOOKS_PATH;
use crate::GitSha;

const UNTRACKED_DIFF_CONCURRENCY: usize = 8;
const MAX_DIFF_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GitDiffToRemote {
    pub sha: GitSha,
    pub diff: String,
}

/// Returns the closest git sha to HEAD that is on a remote as well as the diff to that sha.
/// Configured clean filters and submodule worktree-dirtiness checks are disabled;
/// Git's built-in normalization and submodule commit differences still apply.
/// If the complete patch exceeds the capture limit, returns `None` rather than a partial patch.
pub async fn git_diff_to_remote(cwd: &Path) -> Option<GitDiffToRemote> {
    git_diff_to_remote_result(cwd).await.ok()
}

/// Distinguish bounded omission and timeout from an unavailable comparison.
pub async fn git_diff_to_remote_result(cwd: &Path) -> Result<GitDiffToRemote, String> {
    timeout(GIT_REMOTE_WORKFLOW_TIMEOUT, git_diff_to_remote_inner(cwd))
        .await
        .map_err(|_| "Git remote comparison exceeded its operation deadline; no diff returned".to_owned())?
}

async fn git_diff_to_remote_inner(cwd: &Path) -> Result<GitDiffToRemote, String> {
    // Tracked diffs cover the whole repository with root-relative paths, while untracked
    // listings cover only the command directory with paths relative to it. Run from the root.
    let cwd = cwd.to_path_buf();
    let root = tokio::task::spawn_blocking(move || get_git_repo_root(&cwd))
        .await
        .ok()
        .flatten()
        .ok_or("Git repository root unavailable")?;
    let remotes = get_git_remotes(&root).await.ok_or("Git remote inventory unavailable")?;
    let base_sha = find_closest_sha(&root, &remotes)
        .await
        .ok_or("Git remote comparison base unavailable")?;
    let capture_limit_hit = AtomicBool::new(false);
    let mut unsupported = None;
    let diff = diff_against_sha(&root, &base_sha, &capture_limit_hit, &mut unsupported)
        .await
        .ok_or_else(|| {
            if let Some(path) = unsupported {
                return format!("Git remote patch cannot represent untracked embedded repository {path:?}; no partial diff returned");
            }
            (
            if capture_limit_hit.load(Ordering::Relaxed) {
                "Git remote patch exceeded its bounded capture (16 MiB total patch or per-command diagnostics); no partial diff returned"
            } else {
                "Git remote patch unavailable; no diff returned"
            })
            .to_owned()
        })?;

    Ok(GitDiffToRemote { sha: base_sha, diff })
}

/// Enumerate configured remote-tracking candidates once, binding later
/// merge-base work to the exact tips rather than to mutable names.
async fn remote_ref_tips(cwd: &Path) -> Option<BTreeMap<String, String>> {
    let output = run_git_command_with_timeout(
        &[
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname)%09%(objectname)%09%(symref)",
            "refs/remotes",
        ],
        cwd,
    )
    .await?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut tips = BTreeMap::new();
    for line in text.lines() {
        let (reference, tip) = line.split_once('\t')?;
        let (oid, symref) = tip.split_once('\t')?;
        if !crate::historical::valid_oid(oid) {
            return None;
        }
        if symref.is_empty() {
            tips.insert(reference.to_owned(), oid.to_owned());
        }
    }
    Some(tips)
}

// Keep current branch, default, then additional branches; remotes stay
// origin-first within a branch. Strictly smaller distance wins, preserving
// deterministic preference for equal-distance merge bases.
async fn find_closest_sha(cwd: &Path, remotes: &[String]) -> Option<GitSha> {
    if remotes.is_empty() {
        return None;
    }
    let output = run_git_command_with_timeout(
        &["rev-parse", "HEAD", "--abbrev-ref", "HEAD"],
        cwd,
    )
    .await?;
    output.status.success().then_some(())?;
    let head_info = String::from_utf8(output.stdout).ok()?;
    let mut head_fields = head_info.lines();
    let head = head_fields.next()?;
    let current_branch = head_fields.next()?.trim();
    if !crate::historical::valid_oid(head) || head_fields.next().is_some() {
        return None;
    }

    let prefixes = remotes
        .iter()
        .map(|remote| format!("refs/remotes/{remote}/"))
        .collect::<Vec<_>>();
    let (default_branch, tips) = tokio::join!(
        get_default_branch(cwd, remotes),
        remote_ref_tips(cwd),
    );
    let tips = tips?;
    let mut branches = Vec::new();
    let mut seen = HashSet::new();
    let mut add_branch = |branch: &str| {
        if !branch.is_empty() && branch != "HEAD" && seen.insert(branch.to_string()) {
            branches.push(branch.to_string());
        }
    };
    add_branch(current_branch);
    if let Some(default_branch) = default_branch.as_deref() {
        add_branch(default_branch);
    }
    for prefix in &prefixes {
        for (reference, _) in tips.range(prefix.clone()..) {
            let Some(branch) = reference.strip_prefix(prefix.as_str()) else {
                break;
            };
            add_branch(branch);
        }
    }

    let mut closest = None::<(String, usize)>;
    let mut distances = BTreeMap::<String, usize>::new();
    let mut candidates = BTreeMap::<&str, Vec<&str>>::new();
    // Build candidates in remote preference order without enumerating absent
    // branch/remote pairs. Branch priority is applied during evaluation.
    for prefix in &prefixes {
        for (reference, tip) in tips.range(prefix.clone()..) {
            let Some(branch) = reference.strip_prefix(prefix) else {
                break;
            };
            if !branch.is_empty() && branch != "HEAD" {
                candidates.entry(branch).or_default().push(tip);
            }
        }
    }
    let mut evaluated_tips = HashSet::new();
    for branch in branches {
        for tip in candidates.remove(branch.as_str()).unwrap_or_default() {
            if !evaluated_tips.insert(tip) {
                continue;
            }
            let output = run_git_command_with_timeout(&["merge-base", head, tip], cwd).await?;
            if output.status.code() == Some(1) {
                // This actual candidate has unrelated history.
                continue;
            }
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8(output.stdout).ok()?;
            let base = text.trim();
            if !crate::historical::valid_oid(base) {
                return None;
            }
            if base == head {
                return Some(GitSha::new(head));
            }
            let distance = if let Some(distance) = distances.get(base) {
                *distance
            } else {
                let range = format!("{base}..{head}");
                let Some(output) =
                    run_git_command_with_timeout(&["rev-list", "--count", &range], cwd).await
                else {
                    continue;
                };
                if !output.status.success() {
                    continue;
                }
                let text = String::from_utf8(output.stdout).ok()?;
                let distance = text.trim().parse::<usize>().ok()?;
                distances.insert(base.to_owned(), distance);
                distance
            };
            if closest.as_ref().is_none_or(|(_, best)| distance < *best) {
                closest = Some((base.to_owned(), distance));
            }
        }
    }
    closest.map(|(sha, _)| GitSha::new(&sha))
}

async fn remote_diff_filter_config(git: &Path, cwd: &Path) -> Option<Vec<(OsString, &'static str)>> {
    let args = [
        "config",
        "--null",
        "--includes",
        "--get-regexp",
        r"^filter\..*\.(clean|process|required)$",
    ]
    .map(OsString::from);
    // A raw config query can otherwise silently omit a dubious repository's
    // local configuration. Match the exact checkout that passive inspection
    // is already allowed to read; never use a global safe.directory wildcard.
    let safe_directory = std::path::absolute(cwd).ok()?;
    let output = run_git_command_with_options(
        git,
        &args,
        cwd,
        crate::FsmonitorOverride::Disabled,
        1024 * 1024,
        GitInspectionOptions {
            safe_directory: Some(&safe_directory),
            ..GitInspectionOptions::default()
        },
    )
    .await?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Some(Vec::new());
    }
    if !output.status.success() {
        return None;
    }
    let config = output.stdout.strip_suffix(b"\0")?;
    let mut overrides = BTreeMap::new();
    for entry in config.split(|byte| *byte == 0) {
        let key = entry.split(|byte| *byte == b'\n').next()?;
        let value = if key.ends_with(b".required") {
            "false"
        } else if key.ends_with(b".clean") || key.ends_with(b".process") {
            ""
        } else {
            return None;
        };
        overrides.insert(os_string_from_git_bytes(key)?, value);
    }
    Some(overrides.into_iter().collect())
}

async fn remote_diff_private_index(
    git: &Path,
    cwd: &Path,
) -> Option<(tempfile::TempDir, PathBuf)> {
    let output = run_git_command_with_options(
        git,
        &["rev-parse", "--git-path", "index"].map(OsString::from),
        cwd,
        crate::FsmonitorOverride::Disabled,
        32 * 1024,
        GitInspectionOptions::default(),
    )
    .await?;
    output.status.success().then_some(())?;
    let live = cwd.join(parse_git_path_record(&output.stdout)?);
    tokio::task::spawn_blocking(move || {
        let directory = tempfile::tempdir().ok()?;
        #[cfg(windows)]
        let _ = std::fs::create_dir(directory.path().join("untracked-empty"));
        let copy = directory.path().join("index");
        match std::fs::File::open(live) {
            Ok(mut source) => {
                let modified = source.metadata().ok()?.modified().ok()?;
                let mut target = std::fs::File::create(&copy).ok()?;
                std::io::copy(&mut source, &mut target).ok()?;
                // Git uses the index mtime to identify racily-clean entries.
                target
                    .set_times(std::fs::FileTimes::new().set_modified(modified))
                    .ok()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        Some((directory, copy))
    })
    .await
    .ok()?
}

async fn diff_against_sha(
    cwd: &Path,
    sha: &GitSha,
    capture_limit_hit: &AtomicBool,
    unsupported: &mut Option<OsString>,
) -> Option<String> {
    let git = crate::git_executable_async().await;
    let (fsmonitor, filters, private_index) = tokio::join!(
        detect_local_fsmonitor_override(git, cwd),
        remote_diff_filter_config(git, cwd),
        remote_diff_private_index(git, cwd),
    );
    let mut filters = filters?;
    // Never publish shared-index objects from a private rewrite; EOL
    // warnings alone are not part of the returned patch.
    filters.push((OsString::from("core.splitIndex"), "false"));
    filters.push((OsString::from("core.safecrlf"), "false"));
    let (_private_directory, private_index) = private_index?;
    let remaining = AtomicUsize::new(MAX_DIFF_OUTPUT_BYTES);
    let patch_options = GitInspectionOptions {
        index: Some(&private_index),
        config: &filters,
        stdout_budget: Some(&remaining),
        capture_limit_hit: Some(capture_limit_hit),
        ..GitInspectionOptions::default()
    };
    let tracked_args = [
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--no-color",
        "--binary",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        // Do not run a submodule's own worktree inspection and filters.
        "--ignore-submodules=dirty",
        &sha.0,
        "--",
    ]
    .map(OsString::from);
    let untracked_args = ["ls-files", "-z", "--others", "--exclude-standard"].map(OsString::from);
    let (tracked, untracked) = tokio::join!(
        run_git_command_with_options(
            git,
            &tracked_args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            patch_options,
        ),
        run_git_command_with_options(
            git,
            &untracked_args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            GitInspectionOptions {
                index: patch_options.index,
                ..GitInspectionOptions::default()
            },
        ),
    );
    let tracked = tracked?;
    if !capture_diff_succeeded(&tracked) {
        return None;
    }
    let mut diff = String::from_utf8(tracked.stdout).ok()?;

    let untracked = untracked?;
    if !untracked.status.success() {
        return None;
    }
    let untracked = parse_nul_terminated_paths(untracked.stdout)?;
    if let Some(path) = untracked.iter().find(|path| path.as_encoded_bytes().ends_with(b"/")) {
        *unsupported = Some(path.clone());
        return None;
    }
    #[cfg(windows)]
    append_windows_untracked_patches(
        git,
        cwd,
        fsmonitor,
        patch_options,
        &untracked,
        _private_directory.path(),
        &mut diff,
    )
    .await?;
    #[cfg(not(windows))]
    append_untracked_patches(git, cwd, fsmonitor, patch_options, &untracked, &mut diff).await?;
    Some(diff)
}

fn no_index_patch_args() -> [OsString; 9] {
    [
        "diff",
        "--no-textconv",
        "--no-ext-diff",
        "--no-color",
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-index",
        "--",
    ]
    .map(OsString::from)
}

async fn append_untracked_patches(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    untracked: &[OsString],
    diff: &mut String,
) -> Option<()> {
    let futures = (0..untracked.len()).map(|index| async move {
        let file = &untracked[index];
        let args = no_index_patch_args()
            .into_iter()
            .chain([
                OsString::from(DISABLED_HOOKS_PATH),
                if file == "-" { OsString::from("./-") } else { file.clone() },
            ])
            .collect::<Vec<_>>();
        let output = run_git_command_with_options(
            git,
            &args,
            cwd,
            fsmonitor,
            MAX_DIFF_OUTPUT_BYTES,
            patch_options,
        )
        .await?;
        capture_diff_succeeded(&output).then_some((index, output.stdout))
    });
    // Admit later paths as soon as any child settles, but keep the original
    // ls-files order in the assembled patch.
    let mut captures = stream::iter(futures).buffer_unordered(UNTRACKED_DIFF_CONCURRENCY);
    let mut parts = Vec::new();
    while let Some(capture) = captures.next().await {
        parts.push(capture?);
    }
    parts.sort_unstable_by_key(|(index, _)| *index);
    let captured_bytes =
        MAX_DIFF_OUTPUT_BYTES - patch_options.stdout_budget?.load(Ordering::Relaxed);
    diff.reserve_exact(captured_bytes.checked_sub(diff.len())?);
    for (_, bytes) in parts {
        diff.push_str(str::from_utf8(&bytes).ok()?);
    }
    Some(())
}

#[cfg(windows)]
fn windows_untracked_batch_root(file: &std::ffi::OsStr) -> Option<&str> {
    let file = file.to_str()?;
    // This fast path validates the exact, unquoted patch headers without
    // decoding Git's pathname quoting. Other names keep the single-path path.
    if !file.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) {
        return None;
    }
    let (root, _) = file.split_once('/')?;
    // Using "." for root-level files would change the paths Git looks up in
    // attributes (including anchored rules), even if we fixed the headers.
    (!matches!(root, "" | "-" | "." | "..")).then_some(root)
}

#[cfg(windows)]
async fn append_windows_untracked_patches(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    untracked: &[OsString],
    scratch: &Path,
    diff: &mut String,
) -> Option<()> {
    // Bound both native setup and Windows command-line use. Twice the encoded
    // path length covers UTF-16 and escaping for literal-path arguments.
    const MAX_ARGUMENT_UNITS: usize = 8192;
    const MAX_PATHS_PER_BATCH: usize = 256;
    let empty_directory = scratch.join("untracked-empty");
    let mut object_directory = None;
    let mut directory_batch_supported = true;
    let mut cursor = 0;
    while cursor < untracked.len() {
        let start = cursor;
        let mut units = 0;
        while let Some(file) = untracked.get(cursor) {
            let next = units + file.as_encoded_bytes().len().saturating_mul(2) + 4;
            if cursor - start == MAX_PATHS_PER_BATCH || next > MAX_ARGUMENT_UNITS {
                break;
            }
            units = next;
            cursor += 1;
        }
        // Oversized individual paths still reach the original path.
        if cursor == start {
            cursor += 1;
        }
        let paths = &untracked[start..cursor];
        if paths.len() >= 2 {
            if directory_batch_supported
                && let Some(root) = windows_untracked_batch_root(&paths[0])
                && paths.iter().all(|path| windows_untracked_batch_root(path) == Some(root))
            {
                if capture_windows_untracked_batch(
                    git, cwd, fsmonitor, patch_options, paths, root, &empty_directory, diff,
                )
                .await
                .is_some()
                {
                    continue;
                }
                // Older Git versions may reject directory-diff pathspecs.
                directory_batch_supported = false;
            }
            if object_directory.is_none() {
                object_directory = Some(windows_untracked_objects(git, cwd, fsmonitor, scratch).await);
            }
            if let Some(objects) = object_directory.as_ref().and_then(Option::as_deref)
                && capture_windows_untracked_index(
                    git, cwd, fsmonitor, patch_options, paths, objects, diff,
                )
                .await
                .is_some()
            {
                continue;
            }
        }
        append_untracked_patches(git, cwd, fsmonitor, patch_options, paths, diff).await?;
    }
    Some(())
}

#[cfg(windows)]
async fn windows_untracked_objects(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    scratch: &Path,
) -> Option<PathBuf> {
    let output = run_git_command_with_options(
        git,
        &["rev-parse", "--path-format=absolute", "--git-path", "objects"].map(OsString::from),
        cwd,
        fsmonitor,
        32 * 1024,
        GitInspectionOptions::default(),
    )
    .await?;
    if !output.status.success() {
        return None;
    }
    let alternate = parse_git_path_record(&output.stdout)?;
    if !alternate.is_absolute() {
        return None;
    }
    let records = format!("{}\n", alternate.to_str()?);
    let directory = scratch.join("untracked-objects");
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir(&directory).ok()?;
        std::fs::create_dir(directory.join("info")).ok()?;
        // Keep existing objects visible for the same abbreviated patch IDs,
        // but never write intent-to-add's empty blob to the live object store.
        std::fs::write(directory.join("info").join("alternates"), records).ok()?;
        Some(directory)
    })
    .await
    .ok()?
}

#[cfg(windows)]
async fn capture_windows_untracked_index(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    paths: &[OsString],
    objects: &Path,
    diff: &mut String,
) -> Option<()> {
    use std::os::windows::fs::MetadataExt;

    // Intent-to-add preserves exact repository-relative attribute lookup.
    // Special files use no-index directly: an index entry can interpret
    // symlinks, submodules, or reparse points differently than no-index.
    let worktree = cwd.to_path_buf();
    let candidates = paths.to_vec();
    let parent = objects.parent()?.to_path_buf();
    let index = tokio::task::spawn_blocking(move || {
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        for path in candidates {
            // The established single-file path spells "-" as "./-".
            if path == "-" {
                return None;
            }
            let meta = std::fs::symlink_metadata(worktree.join(path)).ok()?;
            if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return None;
            }
        }
        tempfile::tempdir_in(parent).ok()
    })
    .await
    .ok()??;
    let index_file = index.path().join("index");
    let settings = GitInspectionOptions {
        index: Some(&index_file),
        object_directory: Some(objects),
        stdout_budget: None,
        capture_limit_hit: None,
        ..patch_options
    };
    let mut add_args = ["--literal-pathspecs", "add", "--intent-to-add", "--sparse", "--"]
        .map(OsString::from)
        .to_vec();
    add_args.extend_from_slice(paths);
    let added = run_git_command_with_options(git, &add_args, cwd, fsmonitor, 32 * 1024, settings)
        .await?;
    if !added.status.success() || !added.stderr.is_empty() || !added.stdout.is_empty() {
        return None;
    }
    let diff_args = [
        "diff",
        "--ita-invisible-in-index",
        "--no-textconv",
        "--no-ext-diff",
        "--no-renames",
        "--no-color",
        "--binary",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--ignore-submodules=all",
        "--",
    ]
    .map(OsString::from);
    let remaining = patch_options.stdout_budget?;
    let output = run_git_command_with_options(
        git, &diff_args, cwd, fsmonitor, remaining.load(Ordering::Relaxed), settings,
    )
    .await?;
    if !output.status.success() || !output.stderr.is_empty() {
        return None;
    }
    append_validated_untracked_batch(paths, remaining, &output.stdout, diff)
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
async fn capture_windows_untracked_batch(
    git: &Path,
    cwd: &Path,
    fsmonitor: crate::FsmonitorOverride,
    patch_options: GitInspectionOptions<'_>,
    paths: &[OsString],
    root: &str,
    empty_directory: &Path,
    diff: &mut String,
) -> Option<()> {
    // Comparing two directories makes Git accept literal pathspecs. Use the
    // actual root-relative directory name so Git reads the same paths, with
    // the same attribute lookup and patch labels as single-path no-index.
    let mut args = vec![OsString::from("--literal-pathspecs")];
    args.extend(no_index_patch_args());
    args.push(empty_directory.as_os_str().to_os_string());
    args.push(OsString::from(root));
    for path in paths {
        let arg = path.to_str()?.strip_prefix(root)?.strip_prefix('/')?;
        args.push(OsString::from(arg));
    }
    let remaining = patch_options.stdout_budget?;
    let output = run_git_command_with_options(
        git,
        &args,
        cwd,
        fsmonitor,
        remaining.load(Ordering::Relaxed),
        GitInspectionOptions {
            // Only debit the shared patch budget after validating this
            // speculative capture. No other patch captures run concurrently.
            stdout_budget: None,
            capture_limit_hit: None,
            ..patch_options
        },
    )
    .await?;
    if !capture_diff_succeeded(&output) {
        return None;
    }
    append_validated_untracked_batch(paths, remaining, &output.stdout, diff)
}

#[cfg(windows)]
fn append_validated_untracked_batch(
    paths: &[OsString],
    remaining: &AtomicUsize,
    stdout: &[u8],
    diff: &mut String,
) -> Option<()> {
    let patch = str::from_utf8(stdout).ok()?;
    let mut parts = BTreeMap::new();
    let ends = patch
        .match_indices("\ndiff --git ")
        .map(|(i, _)| i + 1)
        .chain([patch.len()]);
    let mut start = 0;
    for end in ends {
        let block = patch.get(start..end)?;
        start = end;
        let (header, body) = block.split_once('\n')?;
        let (a, b) = crate::apply::parse_diff_git_paths(header.strip_prefix("diff --git ")?)?;
        let a = a.strip_prefix(b"a/")?;
        let b = b.strip_prefix(b"b/")?;
        // Only accept a complete inventory of unchanged pathname identities
        // and ordinary additions. Never take a partial or special-file patch.
        if a != b
            || !matches!(body.lines().next()?, "new file mode 100644" | "new file mode 100755")
            || parts.insert(std::str::from_utf8(a).ok()?.to_owned(), block).is_some()
        {
            return None;
        }
    }
    if parts.len() != paths.len() {
        return None;
    }
    // diff.orderFile and directory traversal can reorder native output.
    let ordered = paths
        .iter()
        .map(|path| parts.remove(path.to_str()?))
        .collect::<Option<Vec<_>>>()?;
    remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(patch.len())
        })
        .ok()?;
    diff.reserve_exact(patch.len());
    for block in ordered {
        diff.push_str(block);
    }
    Some(())
}

fn capture_diff_succeeded(output: &std::process::Output) -> bool {
    output.status.success()
        || (output.status.code() == Some(1) && output.stderr.is_empty())
}

fn parse_nul_terminated_paths(output: Vec<u8>) -> Option<Vec<OsString>> {
    if !output.is_empty() && output.last() != Some(&0) {
        return None;
    }
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(os_string_from_git_bytes)
        .collect()
}

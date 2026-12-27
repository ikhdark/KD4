//! Advisory wakeups followed by bounded, read-only Git and content observations.
mod identity;
mod watch_routes;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use codex_file_watcher::WatchPath;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::historical::{git_diagnostic, read_git_command, relative_git_path, relative_git_paths, spawn_git_read};
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;

const INVALID_INDEX_ENTRY: &str = "invalid index entry";
pub(crate) const INVALID_WORKING_TREE_PATH: &str = "invalid working-tree path";
const TOO_MANY_OBSERVED_FILES: &str = "working-tree observation exceeds 10000 selected files; no whole-selection baseline or wait result";

/// The watch clock excludes setup. Each capture owns two sequential
/// controls (porcelain status then state digest). A notification just
/// before expiry may require both its own capture and a final rescan.
pub const WATCH_CAPTURE_ALLOWANCE: Duration =
    crate::operations::GIT_COMMAND_TIMEOUT.saturating_mul(1 + 2 * 3);
use crate::status::{GitStatus, inspect_status_with_identity};
use identity::{
    FileIdentity, ObservedPath, file_identity, nested_checkout_identity, validate_observed_name,
};
use watch_routes::{WatchRoutes, primary_config_watch_paths, subscribe_working_tree, watch_routes};

pub struct ObservedFile {
    pub path: PathBuf,
    /// Raw file bytes, not normalized Git blob content. None means missing.
    /// Whole-state captures also use tagged identities for links and directories.
    pub sha256: Option<String>,
}

#[derive(Serialize)]
pub struct WorkingTreeObservation {
    #[serde(flatten)]
    pub status: GitStatus,
    /// Scope-bound observation identity, never a coherent-snapshot attestation.
    pub state_sha256: String,
    pub change_detected: bool,
    pub rescan_required: bool,
    pub timed_out: bool,
    #[serde(skip)]
    pub files: Vec<ObservedFile>,
    #[serde(skip)]
    watch_routes: WatchRoutes,
}

impl WorkingTreeObservation {
    /// Apply the displayed-path boundary to a whole-state capture before
    /// handing identities to the process-local ownership journal.
    pub fn ownership_files(&self) -> Vec<(PathBuf, Option<String>)> {
        let paths = displayed_paths(&self.status)
            .into_iter()
            .map(|path| self.status.repository_root.join(path))
            .collect::<BTreeSet<_>>();
        self.files
            .iter()
            .filter(|file| paths.contains(&file.path))
            .map(|file| (file.path.clone(), file.sha256.clone()))
            .collect()
    }
}

/// Observe just the ownership candidates from one displayed status capture.
/// There is deliberately no baseline identity: undisplayed content, refs and
/// watch routes are not observed by this additional ownership capture.
pub async fn inspect_status_with_ownership_candidates(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
) -> Result<(GitStatus, Vec<ObservedFile>), String> {
    let mut status = crate::status::inspect_status(cwd, paths, max_files).await?;
    let files = status.ownership_candidates(|_| true).await;
    Ok((status, files))
}

impl GitStatus {
    /// Narrow displayed paths before any optional content or gitlink reads.
    pub async fn ownership_candidates(&mut self, mut include: impl FnMut(&Path) -> bool) -> Vec<ObservedFile> {
        let mut names = displayed_paths(self)
            .into_iter()
            // Do not traverse embedded repository directory records for hints.
            .filter(|name| !name.ends_with('/'))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let before_validation = names.len();
        names.retain(|name| validate_observed_name(name).is_ok());
        let invalid = before_validation - names.len();
        names.retain(|name| include(&self.repository_root.join(name)));
        let root = self.repository_root.clone();
        let (files, unavailable) = if names.is_empty() {
            (Vec::new(), invalid)
        } else {
            let count = names.len() + invalid;
            match spawn_git_read(move |control| {
                observe_ownership_candidates(&root, &names, invalid, control)
            })
            .await
            {
                Ok(hints) => hints,
                // Without trustworthy path classification, no identities from
                // this enrichment pass can be attributed. Keep the status.
                Err(_) => (Vec::new(), count),
            }
        };
        if unavailable != 0 {
            self.push_warning(&ownership_hints_unavailable(unavailable));
        }
        files
    }
}

fn observe_ownership_candidates(
    root: &Path,
    names: &BTreeSet<String>,
    mut unavailable: usize,
    control: &GitCommandControl,
) -> Result<(Vec<ObservedFile>, usize), String> {
    let physical_root = root.canonicalize().map_err(|error| error.to_string())?;
    let candidates = names.iter().map(String::as_str).collect();
    let gitlinks = candidate_gitlinks(root, &candidates, control)?;
    let mut budget = 64 * 1024 * 1024u64;
    let mut files = Vec::new();
    for (i, name) in names.iter().enumerate() {
        if control.check().is_err() {
            unavailable += names.len() - i;
            break;
        }
        if gitlinks.contains(name)
            || name.match_indices('/').any(|(end, _)| gitlinks.contains(&name[..end]))
        {
            continue;
        }
        let sha256 = match file_identity(&physical_root.join(name), &mut budget, Some(&physical_root)) {
            Ok(FileIdentity::Missing) => None,
            Ok(FileIdentity::Raw { hash, .. }) => Some(hash),
            Ok(FileIdentity::NonRegular(_) | FileIdentity::Skipped) => continue,
            Err(_) => {
                unavailable += 1;
                continue;
            }
        };
        files.push(ObservedFile {
            path: root.join(name),
            sha256,
        });
    }
    Ok((files, unavailable))
}

fn displayed_paths(status: &GitStatus) -> BTreeSet<&str> {
    [&status.staged, &status.unstaged, &status.untracked, &status.conflicted]
        .into_iter()
        .flat_map(|view| &view.files)
        .flat_map(|entry| std::iter::once(entry.path.as_str()).chain(entry.original_path.as_deref()))
        .collect()
}

fn candidate_gitlinks(
    root: &Path,
    candidates: &BTreeSet<&str>,
    control: &GitCommandControl,
) -> Result<BTreeSet<String>, String> {
    // Use only the displayed names for index classification; don't discover
    // untracked files again. Limit batches for Windows command-line escaping.
    const MAX_ARGUMENT_BYTES: usize = 12_000;
    const PREFIX: [&str; 8] = [
        "--literal-pathspecs",
        "ls-files",
        "--stage",
        "--cached",
        "--full-name",
        "--no-recurse-submodules",
        "-z",
        "--",
    ];
    let mut args = PREFIX.to_vec();
    let mut arg_bytes = 0;
    let mut gitlinks = BTreeSet::new();
    let mut collect = |args: &[&str]| {
        let listing = read_state_inventory(root, args, b'\0', control)?;
        for entry in listing.split_terminator('\0') {
            let (header, name) = entry.split_once('\t').ok_or(INVALID_INDEX_ENTRY)?;
            if header.starts_with("160000 ") {
                gitlinks.insert(name.to_owned());
            }
        }
        Ok::<_, String>(())
    };
    for &name in candidates {
        let bytes = name.len() + 3;
        if bytes > MAX_ARGUMENT_BYTES {
            return Err("displayed Git path exceeds ownership classification limit".into());
        }
        if arg_bytes + bytes > MAX_ARGUMENT_BYTES {
            collect(&args)?;
            args.truncate(PREFIX.len());
            arg_bytes = 0;
        }
        args.push(name);
        arg_bytes += bytes;
    }
    if args.len() > PREFIX.len() {
        collect(&args)?;
    }
    Ok(gitlinks)
}

/// Diagnostic boundaries of a positive-timeout working-tree observation.
#[non_exhaustive]
#[derive(Clone, Copy, Debug)]
pub enum WorkingTreeWaitObservation {
    /// The subscription is active and the initial capture matched the baseline.
    Ready,
    /// The actual subscription supplied a wakeup, prior to the next capture.
    Notification { rescan_required: bool },
    /// The wait ended and its final capture is starting.
    DeadlineCapture,
    /// The final status read completed, before reading the rest of the state.
    DeadlineStatusCaptured,
}

/// Zero timeout captures a baseline. A positive timeout subscribes BEFORE
/// capture, compares an optional earlier baseline immediately, then rechecks
/// after wakeups. Wakeups following an unchanged recheck can share a capture;
/// identical observations are not changes.
/// Overflow with native coverage still installed is rechecked in place and an
/// equal state keeps waiting. Degraded or closed coverage, changed watch routes
/// and an overflow at expiry return an explicit rescan observation even if the
/// state is equal.
/// Dropping this future cancels Git children and releases native subscriptions.
pub async fn observe_working_tree(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
    baseline: Option<String>,
    timeout: Duration,
) -> Result<WorkingTreeObservation, String> {
    observe_working_tree_with_wait_observer(cwd, paths, max_files, baseline, timeout, |_| {}).await
}

/// Like observe_working_tree, with synchronous diagnostic callbacks. The
/// observer runs inline and must return promptly; it does not extend the
/// idle deadline and must not block waiting for this capture.
pub async fn observe_working_tree_with_wait_observer(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
    baseline: Option<String>,
    timeout: Duration,
    mut observer: impl FnMut(WorkingTreeWaitObservation) + Send,
) -> Result<WorkingTreeObservation, String> {
    if paths.len() > 64 || !(1..=1000).contains(&max_files) {
        return Err(
            "working-tree observation requires at most 64 paths and max_files 1..1000".into(),
        );
    }
    if baseline.as_deref().is_some_and(|hash| !crate::historical::valid_sha256(hash)) {
        return Err(
            "baseline must be a state_sha256 from the same repository and path selection".into(),
        );
    }
    let mut paths = relative_git_paths(&paths)?;
    paths.sort();
    paths.dedup();
    let (root, routes, primary_configs) = spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let (routes, primary_configs) = if timeout.is_zero() {
            // A baseline has no subscription to compare against. The full
            // capture still reads the state routes for its identity.
            (WatchRoutes::default(), None)
        } else {
            let primary_configs = primary_config_watch_paths(&root, control)?;
            let routes = watch_routes(&root, Some(&primary_configs), control)?;
            (routes, Some(primary_configs))
        };
        Ok((root, routes, primary_configs))
    })
    .await?;
    let mut watches = paths
        .iter()
        .map(|path| WatchPath {
            path: root.join(path),
            recursive: true,
        })
        .collect::<Vec<_>>();
    if paths.is_empty() {
        watches.push(WatchPath {
            path: root.clone(),
            recursive: true,
        });
    }
    // Nonrecursive metadata coverage avoids watching the object database. Both
    // worktree-local and common refs/reftables matter for linked worktrees.
    for directory in routes.state.iter().take(2) {
        watches.push(WatchPath {
            path: directory.clone(),
            recursive: false,
        });
        for name in ["refs", "reftable", "info"] {
            watches.push(WatchPath {
                path: directory.join(name),
                recursive: true,
            });
        }
    }
    if let Some(index) = routes.state.get(2) {
        watches.push(WatchPath {
            path: index.clone(),
            recursive: false,
        });
    }
    for dependency in routes.state.iter().skip(3) {
        watches.push(WatchPath {
            path: dependency.clone(),
            recursive: false,
        });
    }
    watches.push(WatchPath {
        path: root.join(".git"),
        recursive: false,
    });
    for path in &paths {
        for parent in root
            .join(path)
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(&root))
        {
            for name in [".gitignore", ".gitattributes"] {
                watches.push(WatchPath {
                    path: parent.join(name),
                    recursive: false,
                });
            }
        }
    }
    let mut subscription = if timeout.is_zero() {
        None
    } else {
        Some(subscribe_working_tree(watches, &routes.config_sources).await?)
    };
    let mut observed = capture(
        root.clone(),
        paths.clone(),
        max_files,
        primary_configs.as_ref(),
        || {},
    )
    .await?;
    let baseline = baseline.unwrap_or_else(|| observed.state_sha256.clone());
    observed.change_detected = observed.state_sha256 != baseline;
    observed.rescan_required = !timeout.is_zero() && observed.watch_routes != routes;
    if observed.change_detected || observed.rescan_required || timeout.is_zero() {
        return Ok(observed);
    }
    // The wait budget begins after baseline acquisition. Each capture retains
    // its own bounded Git owner; events do not reset this absolute idle deadline.
    let deadline = Instant::now() + timeout;
    let subscription = subscription
        .as_mut()
        .ok_or("working-tree subscription unavailable")?;
    observer(WorkingTreeWaitObservation::Ready);
    const UNCHANGED_CAPTURE_INTERVAL: Duration = Duration::from_millis(25);
    let mut next_capture = Instant::now(); // The first wakeup need not wait.
    loop {
        let event = match tokio::time::timeout_at(deadline, subscription.recv()).await {
            Ok(event) => Some(event.map_err(|error| error.to_string())?),
            Err(_) => None,
        };
        let mut rescan_required = event.as_ref().is_some_and(|event| event.rescan_required);
        if let Some(event) = &event {
            observer(WorkingTreeWaitObservation::Notification {
                rescan_required: event.rescan_required,
            });
        }
        let mut subscription_error = None;
        let coalesce_until = next_capture.min(deadline);
        while event.is_some() && !rescan_required && Instant::now() < coalesce_until {
            // This window never moves when a notification arrives. Check the
            // clock on each iteration even if the receiver is always ready.
            match tokio::time::timeout_at(coalesce_until, subscription.recv()).await {
                Ok(Ok(event)) => {
                    rescan_required |= event.rescan_required;
                    observer(WorkingTreeWaitObservation::Notification {
                        rescan_required: event.rescan_required,
                    });
                }
                Ok(Err(error)) => {
                    subscription_error = Some(error);
                    break;
                }
                Err(_) => break,
            }
        }
        // Lost exact paths are not a change. While the shared watcher still has
        // this subscription's native coverage installed, the fresh capture
        // below is the rescan: an equal state then keeps waiting on the same
        // subscription, as a caller's resubscribe with this baseline would, and
        // a later loss of coverage publishes another rescan notification.
        // Probe before capturing so coverage is live before the state is read.
        let rescan_rechecked = rescan_required && subscription.coverage_live().await;
        if rescan_rechecked {
            // Share the unchanged-capture interval rather than capturing once
            // per overflow burst. Notifications arriving meanwhile stay queued.
            tokio::time::sleep_until(coalesce_until).await;
        }
        let final_capture = event.is_none() || Instant::now() >= deadline;
        // A queued event can win at expiry. Fold its rescan hint into the
        // one final fresh capture instead of restarting the watch.
        if final_capture {
            observer(WorkingTreeWaitObservation::DeadlineCapture);
        }
        observed = capture(
            root.clone(),
            paths.clone(),
            max_files,
            primary_configs.as_ref(),
            || {
                if final_capture {
                    observer(WorkingTreeWaitObservation::DeadlineStatusCaptured);
                }
            },
        )
        .await?;
        observed.change_detected = observed.state_sha256 != baseline;
        // Degraded or closed coverage, a hint folded into the final capture and
        // changed watch routes still return the explicit rescan observation.
        observed.rescan_required = (rescan_required && (!rescan_rechecked || final_capture))
            || observed.watch_routes != routes;
        if observed.change_detected || observed.rescan_required || final_capture {
            observed.timed_out = final_capture && !observed.change_detected && !observed.rescan_required;
            return Ok(observed);
        }
        if let Some(error) = subscription_error {
            return Err(error.to_string());
        }
        next_capture = Instant::now() + UNCHANGED_CAPTURE_INTERVAL;
    }
}

async fn capture(
    root: PathBuf,
    paths: Vec<String>,
    max_files: usize,
    primary_configs: Option<&BTreeSet<PathBuf>>,
    after_status: impl FnOnce() + Send,
) -> Result<WorkingTreeObservation, String> {
    let primary_configs = primary_configs.cloned();
    let status = inspect_status_with_identity(root.clone(), paths.clone(), max_files).await?;
    after_status();
    let status_sha256 = status.status_sha256.clone();
    let (state_sha256, files, routes) = spawn_git_read(move |control| {
        let mut digest = Sha256::new();
        let mut field = |bytes: &[u8]| {
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        };
        field(b"working-tree-observation-v1");
        field(root.as_os_str().as_encoded_bytes());
        field(&(paths.len() as u64).to_le_bytes());
        for path in &paths {
            field(path.as_bytes());
        }
        field(status_sha256.as_bytes());
        let routes = watch_routes(&root, primary_configs.as_ref(), control)?;
        // Config origins are only additional wakeups, not state identity.
        for route in &routes.state {
            field(route.as_os_str().as_encoded_bytes());
        }
        // Unborn HEAD has no object; retain its symbolic branch separately.
        let head = read_git_command(
            &root,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            1024,
            control,
        )?;
        if !head.status.success() && head.status.code() != Some(1) {
            return Err("cannot resolve HEAD for working-tree observation".into());
        }
        field(&head.stdout);
        let symbolic = read_git_command(
            &root,
            &["symbolic-ref", "--quiet", "HEAD"],
            32 * 1024,
            control,
        )?;
        if !symbolic.status.success() && symbolic.status.code() != Some(1) {
            return Err("cannot resolve symbolic HEAD".into());
        }
        field(&symbolic.stdout);
        field(
            read_state_inventory(
                &root,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname) %(symref)",
                ],
                b'\n',
                control,
            )?
            .as_bytes(),
        );
        let mut args = vec![
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "--cached",
            "-z",
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let listing = read_state_inventory(&root, &args, b'\0', control)?;
        field(listing.as_bytes());
        let mut names = BTreeMap::new();
        let mut insert_name = |name: &str, kind: ObservedPath| -> Result<(), String> {
            names.insert(name.to_owned(), kind);
            if names.len() > 10_000 {
                return Err(
                    TOO_MANY_OBSERVED_FILES.into(),
                );
            }
            Ok(())
        };
        for entry in listing.split_terminator('\0') {
            let (header, name) = entry.split_once('\t').ok_or(INVALID_INDEX_ENTRY)?;
            let kind = if header.starts_with("160000 ") {
                ObservedPath::Gitlink
            } else {
                ObservedPath::File
            };
            relative_git_path(name)?;
            insert_name(name, kind)?;
        }
        // Separate framing avoids interpreting an untracked filename containing
        // a tab (or resembling an index header) as a tracked entry.
        let mut args = vec![
            "--literal-pathspecs",
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ];
        args.extend(paths.iter().map(String::as_str));
        let untracked = read_state_inventory(&root, &args, b'\0', control)?;
        field(untracked.as_bytes());
        for name in untracked.split_terminator('\0') {
            let kind = if let Some(directory) = name.strip_suffix('/') {
                relative_git_path(directory)?;
                ObservedPath::EmbeddedRepository
            } else {
                relative_git_path(name)?;
                ObservedPath::File
            };
            // Keep the slash in the inventory key: a tracked file replaced
            // by an embedded repo can have both a file and a directory record.
            insert_name(name, kind)?;
        }
        let physical_root = root.canonicalize().map_err(|error| error.to_string())?;
        let track_file_mode = crate::historical::track_worktree_file_mode(&root, control)?;
        let mut budget = 64 * 1024 * 1024u64;
        let mut files = Vec::new();
        for (record, kind) in names {
            control.check().map_err(|error| error.to_string())?;
            let name = if kind == ObservedPath::EmbeddedRepository {
                record.strip_suffix('/').ok_or("invalid embedded repository record")?
            } else {
                record.as_str()
            };
            validate_observed_name(name)?;
            let path = root.join(name);
            let physical_path = physical_root.join(name);
            field(record.as_bytes());
            if kind != ObservedPath::File {
                // Observe the nested checkout without traversing its files.
                let nested = nested_checkout_identity(&physical_path, kind, control)?;
                field(nested.as_bytes());
                continue;
            }
            let identity = match file_identity(&physical_path, &mut budget, None)? {
                FileIdentity::Missing => None,
                FileIdentity::Raw { hash, executable } => {
                    if track_file_mode {
                        field(if executable { b"100755" } else { b"100644" });
                    }
                    Some(hash)
                }
                FileIdentity::NonRegular(hash) => Some(hash),
                FileIdentity::Skipped => return Err("incomplete whole-state file capture".into()),
            };
            field(identity.as_deref().unwrap_or("missing").as_bytes());
            files.push(ObservedFile {
                path,
                sha256: identity,
            });
        }
        Ok::<_, String>((hex(digest.finalize()), files, routes))
    })
    .await?;
    Ok(WorkingTreeObservation {
        status,
        state_sha256,
        change_detected: false,
        rescan_required: false,
        timed_out: false,
        files,
        watch_routes: routes,
    })
}

// Git can skip an unreadable directory or broken ref with a warning and a
// successful exit. Neither state identity nor gitlink exclusion can use a
// potentially incomplete inventory. An empty, diagnostic-free stream is valid.
fn read_state_inventory(
    root: &Path,
    args: &[&str],
    terminator: u8,
    control: &GitCommandControl,
) -> Result<String, String> {
    let output = read_git_command(root, args, 8 * 1024 * 1024, control)?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!("Git state inventory unavailable: {}", git_diagnostic(&output.stderr)));
    }
    if output.stdout.last().is_some_and(|&byte| byte != terminator) {
        return Err("Git state inventory has an unterminated record".into());
    }
    String::from_utf8(output.stdout).map_err(|_| "Git state inventory requires UTF-8 paths and refs".into())
}

pub(crate) fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn ownership_hints_unavailable(unavailable: usize) -> String {
    format!("Ownership hints unavailable for {unavailable} displayed path(s); the Git status was retained.")
}

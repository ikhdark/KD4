//! Advisory wakeups followed by bounded, read-only Git and content observations.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use codex_file_watcher::{Subscription, WatchPath};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::historical::{
    git_diagnostic, read_git, read_git_command, relative_git_path, spawn_git_read,
    strip_git_line_ending, valid_oid,
};
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;
use crate::status::{GitStatus, inspect_status_with_identity};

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

#[derive(Default, PartialEq, Eq)]
struct WatchRoutes {
    state: Vec<PathBuf>,
    config_sources: BTreeSet<PathBuf>,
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
    let mut names = displayed_paths(&status)
        .into_iter()
        // Do not traverse embedded repository directory records for hints.
        .filter(|name| !name.ends_with('/'))
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    let before_validation = names.len();
    names.retain(|name| validate_observed_name(name).is_ok());
    let invalid = before_validation - names.len();
    let root = status.repository_root.clone();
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
        status.push_warning(&format!(
            "Ownership hints unavailable for {unavailable} displayed path(s); the Git status was retained."
        ));
    }
    Ok((status, files))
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
        let listing = read_git(root, args, 8 * 1024 * 1024, control)?;
        for entry in listing.split_terminator('\0') {
            let (header, name) = entry.split_once('\t').ok_or("invalid index entry")?;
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

fn validate_observed_name(name: &str) -> Result<(), String> {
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
    if baseline
        .as_ref()
        .is_some_and(|hash| hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(
            "baseline must be a state_sha256 from the same repository and path selection".into(),
        );
    }
    let mut paths = paths
        .iter()
        .map(|path| relative_git_path(path))
        .collect::<Result<Vec<_>, _>>()?;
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

async fn subscribe_working_tree(
    mut watches: Vec<WatchPath>,
    config_sources: &BTreeSet<PathBuf>,
) -> Result<Subscription, String> {
    if !config_sources.is_empty() {
        let state_watches = watches.len();
        watches.extend(config_sources.iter().cloned().map(|path| WatchPath {
            path,
            recursive: false,
        }));
        match Subscription::new(watches.clone()).await {
            Ok(subscription) => return Ok(subscription),
            // Native registration is transactional. Inaccessible external
            // scopes must not prevent ordinary watches or the deadline capture.
            Err(_) => watches.truncate(state_watches),
        }
    }
    Subscription::new(watches)
        .await
        .map_err(|error| error.to_string())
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
            read_git(
                &root,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname) %(symref)",
                ],
                8 * 1024 * 1024,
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
        let listing = read_git(&root, &args, 8 * 1024 * 1024, control)?;
        field(listing.as_bytes());
        let mut names = BTreeMap::new();
        for entry in listing.split_terminator('\0') {
            let (header, name) = entry.split_once('\t').ok_or("invalid index entry")?;
            let kind = if header.starts_with("160000 ") {
                ObservedPath::Gitlink
            } else {
                ObservedPath::File
            };
            relative_git_path(name)?;
            names.insert(name.to_owned(), kind);
            if names.len() > 10_000 {
                return Err(
                    "working-tree observation exceeds 10000 selected files; narrow paths".into(),
                );
            }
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
        let untracked = read_git(&root, &args, 8 * 1024 * 1024, control)?;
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
            names.insert(name.to_owned(), kind);
            if names.len() > 10_000 {
                return Err(
                    "working-tree observation exceeds 10000 selected files; narrow paths".into(),
                );
            }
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

fn watch_routes(
    root: &Path,
    primary_configs: Option<&BTreeSet<PathBuf>>,
    control: &GitCommandControl,
) -> Result<WatchRoutes, String> {
    let mut routes = repository_watch_routes(root, control)?;
    // Relative Git paths are relative to the command's checkout directory.
    // Recompute on capture so a changed route returns rescan_required.
    let result = read_git_command(
        root,
        &["config", "--null", "--path", "--get", "core.excludesFile"],
        32 * 1024,
        control,
    )?;
    let excludes = if result.status.success() {
        let path = result.stdout.strip_suffix(b"\0").ok_or("invalid Git excludes path")?;
        let path = crate::historical::path_from_git_bytes(path)?;
        (!path.as_os_str().is_empty()).then(|| root.join(path))
    } else if result.status.code() == Some(1) && result.stderr.is_empty() {
        let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty());
        let home = std::env::var_os("HOME").filter(|value| !value.is_empty());
        #[cfg(windows)]
        let home = home.or_else(|| std::env::var_os("USERPROFILE"));
        xdg.map(PathBuf::from)
            .or_else(|| home.map(|home| PathBuf::from(home).join(".config")))
            .map(|base| root.join(base).join("git").join("ignore"))
    } else {
        return Err(format!("cannot resolve core.excludesFile: {}", git_diagnostic(&result.stderr)));
    };
    routes.extend(excludes);
    let mut config_sources = if let Some(primary_configs) = primary_configs {
        config_source_watch_paths(root, primary_configs, control)?
    } else {
        BTreeSet::new()
    };
    // Nonrecursive metadata coverage already sees these direct children.
    config_sources.retain(|path| {
        !routes.contains(path)
            && !routes
                .iter()
                .take(2)
                .any(|directory| path.parent() == Some(directory.as_path()))
    });
    Ok(WatchRoutes {
        state: routes,
        config_sources,
    })
}

fn primary_config_watch_paths(
    root: &Path,
    control: &GitCommandControl,
) -> Result<BTreeSet<PathBuf>, String> {
    let mut paths = BTreeSet::new();
    // Ask the same Git executable for its system/global locations, including
    // absent config files and its environment overrides. They are stable within
    // the wait; a fresh wait resolves them again.
    for variable in ["GIT_CONFIG_SYSTEM", "GIT_CONFIG_GLOBAL"] {
        let output = advisory_config_output(root, &["var", variable], 32 * 1024, control)?;
        if let Ok(output) = std::str::from_utf8(&output) {
            paths.extend(
                output
                    .lines()
                    .filter_map(|line| config_watch_path(root, line.as_bytes())),
            );
        }
    }
    Ok(paths)
}

fn config_source_watch_paths(
    root: &Path,
    primary_configs: &BTreeSet<PathBuf>,
    control: &GitCommandControl,
) -> Result<BTreeSet<PathBuf>, String> {
    // A file need not define core.excludesFile yet to become its selector.
    // Ask Git for origins and keys, not unrelated configuration values. Git
    // evaluates conditional includes in this checkout; don't watch inactive
    // conditions' target paths.
    const MAX_CONFIG_BYTES: usize = 256 * 1024;
    const MAX_CONFIG_SOURCES: usize = 128;
    let mut paths = primary_configs.clone();
    let definitions = advisory_config_output(
        root,
        &[
            "config",
            "--includes",
            "--null",
            "--show-origin",
            "--name-only",
            "--list",
        ],
        MAX_CONFIG_BYTES,
        control,
    )?;
    let mut has_unconditional_include = false;
    for (origin, key) in config_file_records(&definitions) {
        has_unconditional_include |= key == b"include.path";
        if let Some(path) = config_watch_path(root, origin) {
            paths.insert(path);
        }
        if paths.len() >= MAX_CONFIG_SOURCES {
            return Ok(paths);
        }
    }
    if has_unconditional_include {
        // An absent or empty unconditional include has no origin record of
        // its own. Git expands each path; relative target names are resolved
        // from the file that declares the include.
        let includes = advisory_config_output(
            root,
            &[
                "config",
                "--includes",
                "--null",
                "--show-origin",
                "--path",
                "--get-all",
                "include.path",
            ],
            MAX_CONFIG_BYTES,
            control,
        )?;
        for (origin, target) in config_file_records(&includes) {
            if let Some(path) = config_watch_path(root, origin)
                .and_then(|origin| config_watch_path(origin.parent()?, target))
            {
                paths.insert(path);
            }
            if paths.len() >= MAX_CONFIG_SOURCES {
                break;
            }
        }
    }
    // Git reports no origin for an absent/empty conditional include and does
    // not identify which such conditions matched. They remain deadline-only.
    Ok(paths)
}

fn advisory_config_output(
    root: &Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<Vec<u8>, String> {
    let output = read_git_command(root, args, limit, control);
    control.check().map_err(|error| error.to_string())?;
    // Unsupported queries and bounded output can leave some sources to the
    // deadline capture. Never log config output here.
    Ok(output
        .ok()
        .filter(|output| output.status.success())
        .map_or_else(Vec::new, |output| output.stdout))
}

fn config_file_records(output: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut fields = output
        .strip_suffix(b"\0")
        .unwrap_or_default()
        .split(|&byte| byte == 0);
    // --show-origin --null emits two NUL-terminated fields per record. Ignore
    // non-file origins, including the read owner's command-line hardening.
    std::iter::from_fn(move || {
        loop {
            let origin = fields.next()?;
            let data = fields.next()?;
            if let Some(path) = origin.strip_prefix(b"file:") {
                return Some((path, data));
            }
        }
    })
}

fn config_watch_path(base: &Path, path: &[u8]) -> Option<PathBuf> {
    let path = crate::historical::path_from_git_bytes(path).ok()?;
    if path.as_os_str().is_empty() || path == Path::new("/dev/null") {
        return None;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};

        // Git configuration can be disabled with the DOS null device.
        let null_device = path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("NUL"));
        let device_namespace = matches!(
            path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::DeviceNS(_))
        );
        if null_device || device_namespace {
            return None;
        }
    }
    let path = base.join(path);
    (path.is_absolute() && path.file_name().is_some()).then_some(path)
}

fn repository_watch_routes(root: &Path, control: &GitCommandControl) -> Result<Vec<PathBuf>, String> {
    const MAX_ROUTE_BYTES: usize = 32 * 1024;
    // These queries print in argument order and can share a process. Their
    // line framing is not escaped; preserve the old per-query behavior for
    // paths containing line breaks and other ambiguous framing.
    match read_git(
        root,
        &["rev-parse", "--absolute-git-dir", "--git-common-dir", "--git-path", "index"],
        MAX_ROUTE_BYTES * 3,
        control,
    ) {
        Ok(output) => {
            let records: Vec<_> = output.split_inclusive('\n').collect();
            if records.len() == 3
                && records.iter().all(|record| {
                    record.len() <= MAX_ROUTE_BYTES
                        && record.ends_with('\n')
                        && !strip_git_line_ending(record).is_empty()
                })
            {
                return Ok(records
                    .into_iter()
                    .map(|record| root.join(strip_git_line_ending(record)))
                    .collect());
            }
        }
        Err(error) if control.check().is_err() => return Err(error),
        Err(_) => {}
    }
    [
        ["rev-parse", "--absolute-git-dir"].as_slice(),
        ["rev-parse", "--git-common-dir"].as_slice(),
        ["rev-parse", "--git-path", "index"].as_slice(),
    ]
    .into_iter()
    .map(|args| {
        read_git(root, args, MAX_ROUTE_BYTES, control)
            .map(|text| root.join(strip_git_line_ending(&text)))
    })
    .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ObservedPath {
    File,
    Gitlink,
    EmbeddedRepository,
}

fn nested_checkout_identity(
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
            .map_err(|_| "invalid embedded repository HEAD")?
            .trim();
        if !valid_oid(oid) {
            return Err("invalid embedded repository HEAD".into());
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

enum FileIdentity {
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

fn file_identity(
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
    let parent = path.parent().ok_or("invalid working-tree path")?;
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
        return Err(format!(
            "unsupported non-file working-tree path {}; narrow paths",
            path.display()
        ));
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
        return Err(format!(
            "working-tree capture exceeds 8 MiB/file or 64 MiB total at {}; narrow paths",
            path.display()
        ));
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

pub(crate) fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

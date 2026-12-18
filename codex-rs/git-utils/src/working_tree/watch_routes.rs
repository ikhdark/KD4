//! Resolve repository state routes and advisory configuration watches.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use codex_file_watcher::{Subscription, WatchPath};

use crate::historical::{git_diagnostic, read_git, read_git_command, strip_git_line_ending};
use crate::operations::GitCommandControl;

#[derive(Default, PartialEq, Eq)]
pub(super) struct WatchRoutes {
    pub(super) state: Vec<PathBuf>,
    pub(super) config_sources: BTreeSet<PathBuf>,
}

pub(super) async fn subscribe_working_tree(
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

pub(super) fn watch_routes(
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

pub(super) fn primary_config_watch_paths(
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

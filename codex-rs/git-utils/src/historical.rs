use std::path::PathBuf;
use std::process::Command;

use crate::operations::GitCommandControl;
use crate::operations::run_git_output_with_input;

/// Caller-selected working directories must not inherit repository routing.
/// Explicit index overrides are applied only after these names are removed.
pub(crate) const GIT_ROUTING_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Remove exactly one Git record delimiter, not whitespace in the pathname.
pub(crate) fn strip_git_line_ending(value: &str) -> &str {
    let Some(line) = value.strip_suffix('\n') else {
        return value;
    };
    #[cfg(windows)]
    return line.strip_suffix('\r').unwrap_or(line);
    #[cfg(not(windows))]
    return line;
}

pub(crate) fn git_diagnostic(bytes: &[u8]) -> String {
    const LIMIT: usize = 2048;
    let truncated = bytes.len() > LIMIT;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(LIMIT)]);
    let text = text.trim();
    if truncated {
        format!("{text} … (Git diagnostic truncated)")
    } else {
        text.to_string()
    }
}

pub(crate) struct ReadCancellation(pub(crate) GitCommandControl);

impl Drop for ReadCancellation {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

const READ_TIMEOUT: &str = "Git read exceeded its 30-second deadline; no repository writes were requested";

fn git_read_control_error(error: std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::Interrupted => {
            "Git read cancelled; no repository writes were requested".to_string()
        }
        std::io::ErrorKind::TimedOut => READ_TIMEOUT.to_string(),
        _ => error.to_string(),
    }
}

/// Apply the operation deadline to queue admission as well as running Git.
/// A dropped future aborts queued work and signals cancellation if it already started.
pub(crate) async fn spawn_git_read<T: Send + 'static>(
    run: impl FnOnce(&GitCommandControl) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let control = GitCommandControl::new();
    let deadline = tokio::time::Instant::from_std(control.deadline());
    let _cancellation = ReadCancellation(control.clone());
    let mut task = AbortOnDrop(tokio::task::spawn_blocking(move || {
        control.check().map_err(git_read_control_error)?;
        let output = run(&control)?;
        control.check().map_err(git_read_control_error)?;
        Ok(output)
    }));
    tokio::time::timeout_at(deadline, &mut task.0)
        .await
        .map_err(|_| READ_TIMEOUT.to_string())?
        .map_err(|error| error.to_string())?
}

pub(crate) fn relative_git_path(path: &str) -> Result<String, String> {
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    #[cfg(not(windows))]
    let path = path.to_string();
    if path.is_empty()
        || path.contains(['\0', ':', '\n', '\r'])
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("Git path must be repository-root-relative, without empty, . or .. components".into());
    }
    Ok(path)
}

pub(crate) fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn read_git(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<String, String> {
    String::from_utf8(read_git_bytes(dir, args, limit, control)?)
        .map_err(|_| "Git read requires UTF-8 text".into())
}

/// For output whose free-form metadata (author names, subjects) may use a
/// legacy encoding; ASCII structural fields still decode exactly.
pub(crate) fn read_git_lossy(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&read_git_bytes(dir, args, limit, control)?).into_owned())
}

fn read_git_bytes(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<Vec<u8>, String> {
    let output = read_git_command(dir, args, limit, control)?;
    if !output.status.success() {
        return Err(format!("Git read failed: {}", git_diagnostic(&output.stderr)));
    }
    Ok(output.stdout)
}

/// The same bounded, hardened read owner, retaining exit status and exact bytes.
pub(crate) fn read_git_command(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, String> {
    read_git_command_with(dir, args, None, &[], limit, control)
}

/// `index` replaces the live index (GIT_INDEX_FILE) for commands that would
/// otherwise write refreshed stat data back to it. `config` keys are passed
/// verbatim in a fresh GIT_CONFIG_KEY_n frame: `-c` splits at the first
/// `=`, which repository-named keys may contain (filter driver `x=y`).
pub(crate) fn read_git_command_with(
    dir: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    config: &[(String, &str)],
    limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, String> {
    read_git_command_with_input(dir, args, index, config, limit, control, None)
}

pub(crate) fn read_git_command_with_input(
    dir: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    config: &[(String, &str)],
    limit: usize,
    control: &GitCommandControl,
    input: Option<&[u8]>,
) -> Result<std::process::Output, String> {
    let mut command = Command::new(crate::git_executable());
    for &name in GIT_ROUTING_ENV {
        command.env_remove(name);
    }
    command
        .current_dir(dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        // Disabling replace refs does not disable the legacy graft file.
        .env("GIT_GRAFT_FILE", crate::DISABLED_HOOKS_PATH)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.fsmonitor=false", "-c"])
        .arg(format!("core.hooksPath={}", crate::DISABLED_HOOKS_PATH));
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    if !config.is_empty() {
        for (slot, (key, value)) in config.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{slot}"), key)
                .env(format!("GIT_CONFIG_VALUE_{slot}"), value);
        }
        command.env("GIT_CONFIG_COUNT", config.len().to_string());
    }
    // No safe.directory override: a repository Git does not trust (e.g. a
    // C:\.git another user planted above cwd) is refused below. Every entry
    // point starts with rev-parse, which fails closed, whereas config,
    // hash-object and diff would silently fall back to non-repository mode.
    command.args(args);
    // The shared owner's cancel/timeout text describes working-file writes.
    let output = run_git_output_with_input(command, limit, control, input)
        .map_err(git_read_control_error)?;
    if crate::info::is_dubious_ownership_stderr(output.status.success(), &output.stderr) {
        return Err(format!(
            "Git refused this repository: it is not trusted by Git's safe.directory (dubious ownership), and Git reads never override that. Only the user should add a safe.directory exception, after confirming they trust its owner. Git: {}",
            git_diagnostic(&output.stderr)
        ));
    }
    Ok(output)
}

/// Read raw parents without following grafted/shallow traversal metadata.
pub(crate) fn read_raw_commit_parents<'a>(
    root: &std::path::Path,
    oids: impl IntoIterator<Item = &'a str>,
    max_object_bytes: usize,
    control: &GitCommandControl,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, String> {
    let oids: std::collections::BTreeSet<_> = oids.into_iter().collect();
    let mut parents = std::collections::BTreeMap::new();
    if oids.is_empty() {
        return Ok(parents);
    }
    if !oids.iter().all(|oid| valid_oid(oid)) {
        return Err("invalid raw commit identity".into());
    }
    let mut input = Vec::new();
    for oid in &oids {
        input.extend_from_slice(oid.as_bytes());
        input.push(b'\n');
    }
    // Bound the whole batch as well as individual commit objects.
    let output = read_git_command_with_input(
        root, &["cat-file", "--batch"], None, &[], 16 * 1024 * 1024, control, Some(&input),
    )?;
    if !output.status.success() {
        return Err(format!("cannot read raw Git parents: {}", git_diagnostic(&output.stderr)));
    }
    let mut records = output.stdout.as_slice();
    for oid in oids {
        control.check().map_err(|error| error.to_string())?;
        let mut pieces = records.splitn(2, |byte| *byte == b'\n');
        let line = pieces.next().ok_or("missing raw commit batch header")?;
        let body = pieces.next().ok_or("incomplete raw commit batch header")?;
        let mut header = std::str::from_utf8(line)
            .map_err(|_| "invalid raw commit batch header")?
            .split(' ');
        if header.next() != Some(oid) || header.next() != Some("commit") {
            return Err(format!("raw Git commit {oid} unavailable or not a commit"));
        }
        let size = header.next().and_then(|size| size.parse::<usize>().ok())
            .filter(|size| *size <= max_object_bytes)
            .ok_or("raw Git commit exceeds its object limit")?;
        if header.next().is_some() || body.get(size) != Some(&b'\n') {
            return Err("invalid raw commit batch framing".into());
        }
        let object = &body[..size];
        records = &body[size + 1..];
        let end = object.windows(2).position(|pair| pair == b"\n\n")
            .ok_or("invalid raw commit header")?;
        let mut object_parents = Vec::new();
        for parent in object[..end].split(|byte| *byte == b'\n').filter_map(|line| line.strip_prefix(b"parent ")) {
            let parent = std::str::from_utf8(parent).map_err(|_| "invalid raw commit parent")?;
            if !valid_oid(parent) {
                return Err("invalid raw commit parent".into());
            }
            object_parents.push(parent.to_owned());
        }
        parents.insert(oid.to_owned(), object_parents);
    }
    if !records.is_empty() {
        return Err("unexpected raw commit batch records".into());
    }
    Ok(parents)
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

pub(crate) fn path_from_git_bytes(bytes: &[u8]) -> Result<PathBuf, String> {
    if bytes.contains(&0) {
        return Err("invalid Git path record".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(std::str::from_utf8(bytes).map_err(|error| error.to_string())?))
    }
}

pub(crate) fn track_worktree_file_mode(
    root: &std::path::Path,
    control: &GitCommandControl,
) -> Result<bool, String> {
    if !cfg!(unix) {
        return Ok(false);
    }
    let output = read_git_command(root, &["config", "--bool", "--get", "core.filemode"], 1024, control)?;
    if output.status.success() {
        return match std::str::from_utf8(&output.stdout).ok().map(str::trim) {
            Some("true") => Ok(true),
            Some("false") => Ok(false),
            _ => Err("invalid Git core.filemode setting".into()),
        };
    }
    if output.status.code() == Some(1) && output.stderr.is_empty() && output.stdout.is_empty() {
        return Ok(true);
    }
    Err(format!("cannot resolve Git core.filemode: {}", git_diagnostic(&output.stderr)))
}

pub(crate) fn worktree_is_executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Verbatim config entries that disable every configured clean/process filter
/// driver without running it, for `read_git_command_with`.
pub(crate) fn disabled_filter_config(
    root: &std::path::Path,
    control: &GitCommandControl,
) -> Result<Vec<(String, &'static str)>, String> {
    let output = read_git_command(
        root,
        &["config", "--null", "--name-only", "--get-regexp", r"^filter\..*\.(clean|process|required)$"],
        1024 * 1024,
        control,
    )?;
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Ok(Vec::new());
    }
    if !output.status.success() {
        return Err(format!("cannot discover Git filters: {}", git_diagnostic(&output.stderr)));
    }
    let keys = String::from_utf8(output.stdout).map_err(|_| "Git filter keys must be UTF-8")?;
    if !keys.is_empty() && !keys.ends_with('\0') {
        return Err("Git filter key list is not NUL-terminated".into());
    }
    Ok(keys
        .split_terminator('\0')
        .filter_map(|key| {
            let lower = key.to_ascii_lowercase();
            let value = if lower.ends_with(".required") {
                "false"
            } else if lower.ends_with(".clean") || lower.ends_with(".process") {
                ""
            } else {
                return None;
            };
            lower.starts_with("filter.").then(|| (key.to_string(), value))
        })
        .collect())
}

pub(crate) fn resolve_read_revision(
    root: &std::path::Path,
    revision: &str,
    control: &GitCommandControl,
) -> Result<String, String> {
    if revision.trim().is_empty() || revision.contains(['\0', '\n', '\r']) {
        return Err("revision must be a nonempty Git commit revision".into());
    }
    let oid = read_git(root, &[
        "rev-parse", "--verify", "--end-of-options", &format!("{revision}^{{commit}}"),
    ], 1024, control)?.trim().to_string();
    if !valid_oid(&oid) {
        return Err("Git did not return one immutable commit identity".into());
    }
    Ok(oid)
}

/// Exact, unfiltered blob bytes and their immutable repository identities.
pub struct HistoricalFile {
    pub repository_root: PathBuf,
    pub path: String,
    pub commit_oid: String,
    pub blob_oid: String,
    pub contents: String,
}

/// Resolve a revision once; all subsequent lookups use immutable object IDs.
/// Reuses the bounded Git process/Job owner; dropping this future cancels it.
pub async fn read_historical_file(
    cwd: PathBuf,
    path: String,
    revision: String,
    max_bytes: usize,
) -> Result<HistoricalFile, String> {
    spawn_git_read(move |control| {
        let path = relative_git_path(&path)?;
        let run = |dir: &std::path::Path, args: &[&str], limit: usize| -> Result<String, String> {
            read_git(dir, args, limit, control)
        };
        let root = run(&cwd, &["rev-parse", "--show-toplevel"], 32 * 1024)?;
        let repository_root = PathBuf::from(strip_git_line_ending(&root));
        let commit_oid = resolve_read_revision(&repository_root, &revision, control)?;
        let entry = run(&repository_root, &[
            "--literal-pathspecs", "ls-tree", "-l", "-z", &commit_oid, "--", &path,
        ], 32 * 1024)?;
        let Some((header, name)) = entry.strip_suffix('\0').and_then(|entry| entry.split_once('\t')) else {
            return Err("path is missing at the resolved commit".into());
        };
        let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
        if name != path || fields.len() != 4 || !matches!(fields[0], "100644" | "100755") || fields[1] != "blob" || !valid_oid(fields[2]) {
            return Err("historical read requires one regular file, not a tree, symlink or submodule".into());
        }
        let blob_oid = fields[2].to_string();
        let size = fields[3].parse::<usize>().map_err(|_| "invalid Git blob size")?;
        if size > max_bytes {
            return Err(format!("historical blob exceeds the {max_bytes}-byte read limit"));
        }
        let contents = run(&repository_root, &["cat-file", "blob", &blob_oid], max_bytes)?;
        if contents.len() != size {
            return Err("Git blob size changed during capture".into());
        }
        Ok(HistoricalFile { repository_root, path, commit_oid, blob_oid, contents })
    }).await
}

//! Plan guarded path-reference repairs for explicit native file moves.
use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::MaybeApplyPatchVerified;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::session::turn_context::TurnEnvironment;
use crate::tools::hook_names::HookToolName;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;

const DEADLINE: Duration = Duration::from_secs(3);
const INPUT_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 256 * 1024;
const FILE_LIMIT: usize = 64;
const REPLACEMENT_LIMIT: usize = 256;
const END_PATCH: &str = "*** End Patch";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairPlan {
    version: u32,
    edits: Vec<Edit>,
    #[serde(default)]
    skipped: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    source_sha256: String,
    changes: Vec<Replacement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    from: String,
    to: String,
    count: usize,
}

pub(super) async fn prepare(
    action: ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    cancellation: &CancellationToken,
) -> (ApplyPatchAction, Option<String>) {
    // Ordinary patches, including deletes with no proven destination, do not
    // even probe for KDR. Never guess a move from an add/delete pair.
    if !action.changes().values().any(|change| {
        matches!(
            change,
            ApplyPatchFileChange::Update {
                move_path: Some(_),
                ..
            }
        )
    }) {
        return (action, None);
    }
    let planned = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("turn cancelled"),
        result = tokio::time::timeout(DEADLINE, plan(&action, ctx, environment)) => {
            result.unwrap_or(Err("repair planning deadline exceeded"))
        }
    };
    match planned {
        Ok((candidate, incomplete)) => (
            candidate.unwrap_or(action),
            incomplete.then(|| "KDR source-path repair did not cover all eligible files.".into()),
        ),
        Err(reason) => (
            action,
            Some(format!("KDR source-path repair skipped: {reason}.")),
        ),
    }
}

async fn plan(
    action: &ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
) -> Result<(Option<ApplyPatchAction>, bool), &'static str> {
    let turn = &ctx.turn;
    let policy = turn.file_system_sandbox_policy();
    // The planner is a local read-only child, not a route around executor
    // visibility or a way to launch host code on a remote turn's behalf.
    if !cfg!(windows)
        || environment.environment.is_remote()
        || !policy.has_full_disk_read_access()
        || matches!(
            turn.permission_profile(),
            codex_protocol::models::PermissionProfile::External { .. }
        )
    {
        return Err("requires a local environment with unrestricted reads");
    }
    let hooks = ctx.session.hooks();
    let handler = match ctx.tool_name.to_string().as_str() {
        "exec_command" => HookToolName::exec_command(),
        "shell_command" => HookToolName::shell_command(),
        "apply_patch" => HookToolName::apply_patch(),
        _ => HookToolName::bash(),
    };
    if [handler, HookToolName::apply_patch()]
        .iter()
        .any(|name| hooks.has_pre_tool_use_handler_for(name.name(), name.matcher_aliases()))
    {
        return Err("a pre-tool hook governs the submitted patch");
    }

    let cwd = action
        .cwd
        .to_abs_path()
        .map_err(|_| "local patch directory unavailable")?;
    let local_cwd = cwd.clone();
    let root = tokio::task::spawn_blocking(move || {
        codex_git_utils::get_git_repo_root(local_cwd.as_path())
    })
    .await
    .map_err(|_| "checkout lookup could not complete")?
    .ok_or("patch directory is not in a Git checkout")?;
    let root_text = root.to_str().ok_or("checkout path is not Unicode")?;
    let args =
        codex_apply_patch::parse_patch(&action.patch).map_err(|_| "patch cannot be extended")?;
    if args.hunks.len() > FILE_LIMIT || args.revision_guards.len() > FILE_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    let mut moves = Vec::new();
    let mut excluded = BTreeSet::new();
    for (source, change) in action.changes() {
        if let Some(relative) = relative_path(&root, source) {
            excluded.insert(relative);
        }
        if let ApplyPatchFileChange::Update {
            move_path: Some(dest),
            ..
        } = change
        {
            // Overwrites, case-only renames and paths outside the selected
            // checkout don't provide a fresh unambiguous destination.
            let old =
                relative_path(&root, source).ok_or("move is outside the selected checkout")?;
            let new = relative_path(&root, dest).ok_or("move is outside the selected checkout")?;
            if path_key(&old) == path_key(&new) || action.destination_preimage(dest).is_some() {
                return Err("move does not have a fresh distinct destination");
            }
            excluded.insert(new.clone());
            moves.push((old, new));
        }
    }
    // The action map retains final changes; do not mistake a flattened
    // sequence of hunks for a set of independent one-to-one moves.
    if moves.len()
        != args
            .hunks
            .iter()
            .filter(|hunk| {
                matches!(
                    hunk,
                    codex_apply_patch::Hunk::UpdateFile {
                        move_path: Some(_),
                        ..
                    }
                )
            })
            .count()
    {
        return Err("patch does not contain independent moves");
    }
    let move_paths = moves
        .iter()
        .flat_map(|(old, new)| [path_key(old), path_key(new)])
        .collect::<BTreeSet<_>>();
    if move_paths.len() != 2 * moves.len() {
        return Err("patch does not contain independent moves");
    }
    let mut seen_move_paths = BTreeSet::new();
    for hunk in &args.hunks {
        let source = hunk
            .resolve_path(&action.cwd)
            .map_err(|_| "invalid patch endpoint")?;
        let dest = match hunk {
            codex_apply_patch::Hunk::UpdateFile {
                move_path: Some(path),
                ..
            } => Some(
                action
                    .cwd
                    .join(path.to_str().ok_or("move path is not Unicode")?)
                    .map_err(|_| "invalid patch endpoint")?,
            ),
            _ => None,
        };
        for endpoint in std::iter::once(source).chain(dest) {
            if let Some(path) = relative_path(&root, &endpoint) {
                let key = path_key(&path);
                if move_paths.contains(&key) && !seen_move_paths.insert(key) {
                    return Err("another hunk also changes a move endpoint");
                }
            }
        }
    }
    for guard in &args.revision_guards {
        if let Some(path) = guard
            .path
            .to_str()
            .and_then(|path| action.cwd.join(path).ok())
            && let Some(relative) = relative_path(&root, &path)
        {
            excluded.insert(relative);
        }
    }
    if excluded.len() > FILE_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    moves.sort_unstable();
    let request = serde_json::to_vec(&json!({
        "version": 1, "root": root_text,
        "moves": moves.iter().map(|(old, new)| json!({"from": old, "to": new})).collect::<Vec<_>>(),
        "exclude": &excluded,
    }))
    .map_err(|_| "cannot encode a repair request")?;
    if request.len() > INPUT_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    let response = run_kdr(root.clone(), request).await?;
    if response.version != 1
        || response.edits.len() > FILE_LIMIT
        || response
            .edits
            .iter()
            .map(|edit| edit.changes.len())
            .sum::<usize>()
            > REPLACEMENT_LIMIT
    {
        return Err("invalid KDR repair plan");
    }
    let incomplete = response.skipped.is_some();
    if response.edits.is_empty() {
        return Ok((None, incomplete));
    }

    let sandbox = turn.file_system_sandbox_context(None, environment.cwd());
    let permission_cwd = environment
        .cwd()
        .to_abs_path()
        .map_err(|_| "local environment working directory unavailable")?;
    let write_access = policy.prepare_access_with_cwd(permission_cwd.as_path());
    let fs = environment.environment.get_filesystem();
    let mut seen = excluded
        .iter()
        .map(|path| path_key(path))
        .collect::<BTreeSet<_>>();
    let mut suffix = String::new();
    let mut endpoints = Vec::with_capacity(response.edits.len());
    for edit in response.edits {
        if !portable_relative(&edit.path)
            || !seen.insert(path_key(&edit.path))
            || edit.source_sha256.len() != 64
            || !edit
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            || edit.changes.is_empty()
        {
            return Err("invalid KDR repair endpoint or source guard");
        }
        let target =
            codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root.join(&edit.path))
                .map_err(|_| "invalid KDR repair endpoint")?;
        let target_uri = PathUri::from_abs_path(&target);
        if !write_access.can_write_path(target.as_path())
            || target
                .parent()
                .is_none_or(|parent| !write_access.can_write_path(parent.as_path()))
            || fs
                .canonicalize(&target_uri, Some(&sandbox))
                .await
                .ok()
                .as_ref()
                != Some(&target_uri)
        {
            return Err("a repair endpoint lacks write authority or resolves elsewhere");
        }
        endpoints.push(target_uri);
        // Native patch textual paths are absolute and use forward slashes on
        // Windows; JSON serialization keeps literal data out of patch syntax.
        let label = target
            .as_path()
            .to_str()
            .ok_or("invalid KDR repair endpoint")?;
        if label.contains(['\r', '\n']) {
            return Err("invalid KDR repair endpoint");
        }
        let label = if cfg!(windows) {
            label.replace('\\', "/")
        } else {
            label.into()
        };
        writeln!(suffix, "*** Update File: {label}").map_err(|_| "cannot encode repair patch")?;
        for change in edit.changes {
            if change.from.is_empty() || change.from == change.to || change.count != 1 {
                return Err("invalid KDR literal replacement");
            }
            let old =
                serde_json::to_string(&change.from).map_err(|_| "cannot encode repair patch")?;
            let new =
                serde_json::to_string(&change.to).map_err(|_| "cannot encode repair patch")?;
            writeln!(
                suffix,
                "@@ codex-replace 1 sha256:{}\n-{old}\n+{new}",
                edit.source_sha256
            )
            .map_err(|_| "cannot encode repair patch")?;
        }
    }
    if !ApplyPatchRuntime::automatic_updates_authorized(ctx, environment, endpoints).await {
        return Err("repair endpoints are outside the active assignment");
    }

    let body = action
        .patch
        .trim_end()
        .strip_suffix("\n*** End Patch")
        .ok_or("patch cannot be extended")?;
    let combined = format!("{body}\n{suffix}{END_PATCH}");
    let args =
        codex_apply_patch::parse_patch(&combined).map_err(|_| "cannot encode repair patch")?;
    let verified =
        codex_apply_patch::verify_apply_patch_args(args, &action.cwd, fs.as_ref(), Some(&sandbox))
            .await;
    let MaybeApplyPatchVerified::Body(candidate) = verified else {
        return Err("repair guards or native patch verification did not match");
    };
    if !action
        .changes()
        .iter()
        .all(|(path, change)| candidate.changes().get(path) == Some(change))
    {
        return Err("original patch changed during repair planning");
    }
    Ok((Some(candidate), incomplete))
}

fn relative_path(root: &Path, path: &PathUri) -> Option<String> {
    let absolute = path.to_abs_path().ok()?;
    let path = absolute.as_path().strip_prefix(root).ok()?.to_str()?;
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into()
    };
    portable_relative(&path).then_some(path)
}

fn portable_relative(path: &str) -> bool {
    path == path.trim()
        && !path.contains(['\\', ':', '\0', '\r', '\n'])
        && path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..") && !segment.eq_ignore_ascii_case(".git")
        })
}

fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

fn installed_launcher(excluded: Option<&Path>) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    // Resolve only relative to KD4's installation or source build. Never run a
    // launcher or Python module from the checkout whose source is being edited.
    let executable = std::env::current_exe().ok();
    let bin = executable.as_deref().and_then(Path::parent);
    let install = bin.and_then(Path::parent);
    let install_parent = install.and_then(Path::parent);
    let source_parent = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3);
    let name = "kdr.cmd";
    [bin, install, install_parent, source_parent]
        .into_iter()
        .flatten()
        .flat_map(|parent| ["KDR", "kdr"].map(|name| parent.join(name)))
        .find_map(|root| {
            let root = root.canonicalize().ok()?;
            if excluded.is_some_and(|checkout| root.starts_with(checkout)) {
                return None;
            }
            // A recognized installation may be an ancestor of the selected
            // checkout. Check each resolved executable/module against both roots.
            let launcher = root.join(name);
            // Match kdr.cmd's grouped-first entrypoint selection. An unsafe or
            // incomplete grouped launcher must not be accepted via the flat runtime.
            let grouped = root.join("scripts/backend");
            let grouped_layout = grouped.join("kdr/__main__.py").try_exists().ok()?;
            let source = if grouped_layout { &grouped } else { &root };
            let mut sources = vec![
                launcher.clone(),
                source.join("kdr/__main__.py"),
                source.join("kdr/__init__.py"),
                source.join("rolloutdetect/__init__.py"),
                source.join("rolloutdetect/source_path_repair.py"),
            ];
            if grouped_layout {
                // The launcher adds this directory before importing rolloutdetect.
                sources.extend(["kdr.py", "rolloutdetect.py", "scripts.py"].map(|name| {
                    grouped.join("compat").join(name)
                }));
                sources.push(root.join("scripts/__init__.py"));
            }
            for path in sources {
                let resolved = path.canonicalize().ok()?;
                if !resolved.is_file()
                    || !resolved.starts_with(&root)
                    || excluded.is_some_and(|checkout| resolved.starts_with(checkout))
                {
                    return None;
                }
            }
            Some(launcher)
        })
}

pub(crate) fn benchmark_results_location() -> Option<PathBuf> {
    let launcher = installed_launcher(None)?;
    let root = launcher.parent()?;
    let results = root.join("benchmark-results");
    let resolved = results.canonicalize().ok()?;
    (resolved.is_dir() && resolved.starts_with(root)).then_some(resolved)
}

pub(crate) fn benchmark_session_results() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let path = PathBuf::from(std::env::var_os("KDR_BENCHMARK_RESULTS")?);
    if !path.is_absolute() || path.file_name()? != "benchmark-results" {
        return None;
    }
    let root = path.parent()?.canonicalize().ok()?;
    let archive = path.canonicalize().ok()?;
    (root.join("kdr.cmd").is_file()
        && archive.is_dir()
        && archive.parent() == Some(root.as_path()))
        .then_some(archive)
}

/// A native failure to observe a KDR diagnostic cannot become a successful
/// terminal just because the model stops. KDR owns writing and settling holds.
#[cfg(windows)]
pub(crate) fn pending_kdr_diagnostics(cwd: &Path, thread_id: &str) -> Option<serde_json::Value> {
    use std::fs;
    use std::io::Read;
    use std::os::windows::fs::MetadataExt;

    fn ordinary(path: &Path, directory: bool) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_attributes() & 0x400 == 0
                && if directory { meta.is_dir() } else { meta.is_file() }
        })
    }

    fn receipt_path(path: &Path, settled: bool) -> Option<PathBuf> {
        if !ordinary(path, false) {
            return None;
        }
        let mut text = String::new();
        fs::File::open(path).ok()?.take(16 * 1024 + 1).read_to_string(&mut text).ok()?;
        let path = PathBuf::from(if settled { text.strip_suffix('\n')? } else { &text });
        if !path.is_absolute()
            || (settled
                && (path.file_name().and_then(|name| name.to_str()) != Some("summary.json")
                    || !ordinary(&path, false)))
        {
            return None;
        }
        Some(path)
    }

    let benchmark = benchmark_session_results().and_then(|archive| {
        let path = PathBuf::from(std::env::var_os("KDR_BENCHMARK_RUN_WORKSPACE")?);
        let scope = path.canonicalize().ok()?;
        let scratch = archive.parent()?.join(".local").join("scratch");
        let owner = scope.parent()?;
        let name = scope.file_name()?.to_str()?;
        (owner.parent() == Some(scratch.as_path())
            && ordinary(&path, true)
            && ordinary(owner, true)
            && match owner.file_name()?.to_str()? {
                "benchmark-script" => name.starts_with("work-"),
                "benchmark-dispatch" => name.starts_with("kdr-benchmark-"),
                _ => false,
            })
            .then(|| scope.join("verification-work"))
    });
    let workspace = benchmark.or_else(|| {
        let archive = cwd.ancestors()
            .map(|root| root.join("benchmark-results"))
            .find(|archive| {
                let Some(root) = archive.parent() else { return false };
                root.join("kdr.cmd").is_file()
                    && (root.join("scripts/evidence/rolloutdetect/verification_capabilities.py").is_file()
                        || root.join("backend/rolloutdetect/verification_capabilities.py").is_file())
                    && ordinary(archive, true)
            })
            .or_else(benchmark_results_location)?;
        let verification = archive.join("verification");
        let thread_index = verification.join("by-thread");
        if !ordinary(&verification, true) || !ordinary(&thread_index, true) {
            return None;
        }
        Some(thread_index.join(thread_id))
    })?;

    let registered = match fs::symlink_metadata(&workspace) {
        Ok(_) if ordinary(&workspace, true) => fs::read_dir(&workspace).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        _ => None,
    };
    let mut receipts = Vec::new();
    let mut count = 0;
    let mut unreadable = registered.is_none();
    if let Some(entries) = registered {
        for (index, entry) in entries.enumerate() {
            let Ok(entry) = entry else {
                unreadable = true;
                break;
            };
            if index >= 4096 {
                unreadable = true;
                break;
            }
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("required") {
                continue;
            }
            if receipt_path(&path.with_extension("settled"), true).is_some() {
                continue;
            }
            count += 1;
            if receipts.len() < 8 {
                receipts.push(receipt_path(&path, false).unwrap_or(path));
            }
        }
    }
    if count == 0 && !unreadable {
        return None;
    }
    Some(serde_json::json!({
        "state": "incomplete",
        "pending": count,
        "receipts": receipts,
        "workspace": workspace,
        "unreadable": unreadable,
    }))
}

#[cfg(not(windows))]
pub(crate) fn pending_kdr_diagnostics(_cwd: &Path, _thread_id: &str) -> Option<serde_json::Value> {
    None
}

fn planner_launch(
    checkout: &Path,
) -> Result<(PathBuf, std::collections::HashMap<String, String>), &'static str> {
    let checkout = checkout
        .canonicalize()
        .map_err(|_| "cannot resolve the selected checkout")?;
    let launcher = installed_launcher(Some(&checkout))
        .ok_or("no KDR runtime was found outside the checkout being edited")?;
    let env = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let name = key.to_ascii_uppercase();
            if name == "PATH" {
                let paths = std::env::split_paths(&value).filter(|path| {
                    path.is_absolute()
                        && path
                            .canonicalize()
                            .is_ok_and(|path| !path.starts_with(&checkout))
                });
                return Some((key, std::env::join_paths(paths).ok()?.into_string().ok()?));
            }
            if name == "KDR_PYTHON" {
                // An explicit host interpreter is allowed; a turn-local or
                // checkout-relative interpreter is not a trusted runtime.
                let path = Path::new(&value);
                return (path.is_absolute()
                    && path
                        .canonicalize()
                        .is_ok_and(|path| !path.starts_with(&checkout)))
                .then(|| value.into_string().ok().map(|value| (key, value)))
                .flatten();
            }
            matches!(
                name.as_str(),
                "PATHEXT"
                    | "OS"
                    | "SYSTEMROOT"
                    | "WINDIR"
                    | "COMSPEC"
                    | "USERPROFILE"
                    | "LOCALAPPDATA"
                    | "APPDATA"
                    | "HOME"
                    | "XDG_DATA_HOME"
                    | "TEMP"
                    | "TMP"
                    | "TMPDIR"
                    | "SCOOP"
                    | "LANG"
                    | "LC_ALL"
            )
            .then(|| value.into_string().ok().map(|value| (key, value)))
            .flatten()
        })
        .collect();
    Ok((launcher, env))
}

async fn run_kdr(checkout: PathBuf, request: Vec<u8>) -> Result<RepairPlan, &'static str> {
    let (launcher, env) = tokio::task::spawn_blocking(move || planner_launch(&checkout))
        .await
        .map_err(|_| "KDR launcher lookup could not complete")??;
    let launcher = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(launcher)
        .map_err(|_| "invalid KDR launcher path")?;
    let cwd = launcher
        .as_path()
        .parent()
        .ok_or("KDR launcher has no working directory")?;

    // Run the fixed launcher from its trusted directory. No path or patch
    // content is interpolated into the command-interpreter payload.
    let system_root = env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("SYSTEMROOT"))
        .map(|(_, path)| Path::new(path))
        .filter(|path| path.is_absolute())
        .ok_or("Windows system directory is unavailable")?;
    let cmd = system_root.join("System32/cmd.exe");
    let program = cmd.to_str().ok_or("CMD path is not Unicode")?;
    let args = ["/d", "/s", "/v:off", "/c", r".\kdr.cmd path-repair"].map(str::to_owned);
    let codex_utils_pty::SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = codex_utils_pty::spawn_pipe_process(program, &args, cwd, &env, &None)
        .await
        .map_err(|_| "KDR planner could not be started")?;
    let input = async {
        session
            .writer_sender()
            .send(request)
            .await
            .map_err(|_| "KDR planner did not accept input")?;
        session
            .close_stdin_ordered()
            .await
            .map_err(|_| "KDR planner input did not close")
    };
    let exit = async {
        exit_rx
            .await
            .map_err(|_| "KDR planner exit status unavailable")
    };
    // The native pipe owner retains descendant cleanup if this future times out
    // or is cancelled. Drain both streams before consuming even a successful exit.
    let (_, output, _, code) = tokio::try_join!(
        input,
        collect(stdout_rx, OUTPUT_LIMIT),
        collect(stderr_rx, 16 * 1024),
        exit,
    )?;
    if code != 0 {
        return Err("KDR planner could not complete within its scope or budget");
    }
    serde_json::from_slice(&output).map_err(|_| "invalid KDR repair plan")
}

async fn collect(
    mut stream: mpsc::Receiver<Vec<u8>>,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    while let Some(chunk) = stream.recv().await {
        if chunk.len() > limit.saturating_sub(output.len()) {
            return Err("KDR planner exceeded its output budget");
        }
        output.extend(chunk);
    }
    Ok(output)
}

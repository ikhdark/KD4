//! Owns how a failed check runs again in the private copy, and what its result says there.

use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_command_analysis::failure::progress;
use codex_command_analysis::failure::read_failure;
use codex_git_utils::CopyLease;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use super::blocking;
use super::refusal;
use crate::FunctionCallError;
use crate::tools::check_history::Run;
use crate::tools::check_history::Suspects;
use crate::tools::check_history::Work;
use crate::tools::check_history::unread_output;

/// A build of a large workspace from scratch takes several of them.
const MIN_FREE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const TARGET_DIR: &str = "--target-dir";
const TARGET_DIR_ENV: &str = "CARGO_TARGET_DIR";

const CANNOT_REPEAT: &str = "This launch cannot run again by itself: it has several commands, computed words or piped input, or a managed build starts it. Launch the check alone with program and args, and use the call_id of that failure.";
const UNKNOWN_PATHS: &str = "paths can hold only files that the plan lists";

/// What a run in the private copy shows about the original failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Judgement {
    Passes,
    SameFailure,
    OtherFailure,
}

pub(super) async fn judge(
    run: &Arc<Run>, copy: PathBuf, exit_code: Option<i32>, output: String,
) -> Result<Judgement, FunctionCallError> {
    if exit_code == Some(0) {
        return Ok(Judgement::Passes);
    }
    let run = Arc::clone(run);
    blocking(move || {
        let text = crate::tools::context::strip_ansi_sequences(&output);
        // An absolute path in the copy is the same file as the one in the checkout.
        let text = moved(&text, &copy, &run.launch.root);
        let seen = read_failure(&text, exit_code);
        let Some(original) = &run.failure else { return Ok(Judgement::OtherFailure) };
        // Where nothing was recognized, only the same text is the same failure.
        let is_same = original.class == seen.class && match &run.unread {
            Some(unread) => seen.problems.is_empty() && *unread == unread_output(&text),
            None => !progress(original, &seen).same.is_empty(),
        };
        Ok(if is_same { Judgement::SameFailure } else { Judgement::OtherFailure })
    }).await
}

pub(super) async fn prepare(
    run: &Arc<Run>, suspects: Arc<Suspects>, lease: Arc<CopyLease>, home: PathBuf, paths: Vec<String>,
) -> Result<Value, FunctionCallError> {
    let Some(work) = run.launch.work.clone() else { return Err(refusal(CANNOT_REPEAT)) };
    if paths.iter().any(|path| !suspects.files.iter().any(|file| file.path == *path)) {
        return Err(refusal(UNKNOWN_PATHS));
    }
    let root = run.launch.root.clone();
    blocking(move || {
        if let Some(free) = free_bytes(&home) && free < MIN_FREE_BYTES {
            return Err(format!(
                "Only {} GB are free where KD4 keeps its private copy. A build there can need more than 10 GB.",
                free / (1024 * 1024 * 1024),
            ));
        }
        let snapshots = &suspects.snapshots;
        let tree = snapshots.compose(&suspects.passed, &suspects.failed, &paths)?;
        lease.check_out(&tree)?;
        launch(&work, &root, &lease.root(), &lease.build_folder()?)
    }).await
}

/// The same command on the private copy. Its builds must not replace those of the checkout.
fn launch(work: &Work, root: &Path, copy: &Path, build: &Path) -> Result<Value, String> {
    let in_copy = |text: &str| moved(text, root, copy);
    let directory = work.directory.strip_prefix(root).map_err(|error| error.to_string())?;
    let build = build.to_string_lossy().into_owned();
    let mut words = Vec::new();
    let mut is_target = false;
    for word in &work.argv {
        words.push(match word.split_once('=') {
            _ if std::mem::take(&mut is_target) => build.clone(),
            Some((TARGET_DIR, _)) => format!("{TARGET_DIR}={build}"),
            _ => in_copy(word),
        });
        is_target = word == TARGET_DIR;
    }
    let (program, args) = words.split_first().ok_or("empty command")?;
    let mut env = work.env.iter().map(|(name, value)| (name.clone(), in_copy(value)))
        .collect::<std::collections::BTreeMap<_, _>>();
    env.retain(|name, _| !name.eq_ignore_ascii_case(TARGET_DIR_ENV));
    env.insert(TARGET_DIR_ENV.into(), build);
    // Joined with an empty path, a folder gets a trailing separator.
    let workdir = if directory.as_os_str().is_empty() { copy.to_path_buf() } else { copy.join(directory) };
    Ok(json!({"program": program, "args": args, "workdir": workdir, "env": env}))
}

/// Names one folder instead of the other, in either spelling. A command that still named the checkout
/// would run on the checkout itself.
fn moved(text: &str, from: &Path, to: &Path) -> String {
    let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
    let native = replace_folder(text, &from.replace('/', "\\"), &to.replace('/', "\\"));
    replace_folder(&native, &from.replace('\\', "/"), &to.replace('\\', "/"))
}

fn replace_folder(text: &str, folder: &str, by: &str) -> String {
    // The same length in both, so that a position fits either.
    let (lower, folder) = (text.to_ascii_lowercase(), folder.to_ascii_lowercase());
    let (mut replaced, mut rest) = (String::new(), 0);
    while let Some(found) = lower[rest..].find(&folder).map(|found| rest + found) {
        let end = found + folder.len();
        let is_whole = lower[end..].chars().next().is_none_or(|next| matches!(next, '\\' | '/' | '"' | '\'' | ';' | ' '));
        replaced.push_str(&text[rest..found]);
        replaced.push_str(if is_whole { by } else { &text[found..end] });
        rest = end;
    }
    replaced + &text[rest..]
}

fn free_bytes(folder: &Path) -> Option<u64> {
    let folder = folder.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let mut free = 0;
    // SAFETY: the folder is a NUL-terminated string, and only the first result is asked for.
    let found = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            folder.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut(),
        )
    };
    (found != 0).then_some(free)
}

//! Prepare the native Windows write boundary after normal command admission.
//! The process launcher, not command classification, enforces source protection.
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use codex_sandboxing::SandboxCommand;

use crate::session::turn_context::{TurnContext, TurnEnvironment};
use crate::tools::sandboxing::{ToolCtx, ToolError};

#[derive(Default)]
struct Coverage(Mutex<HashSet<String>>);

pub(crate) fn covers_call(turn: &TurnContext, call_id: &str) -> bool {
    turn.extension_data
        .get::<Coverage>()
        .is_some_and(|coverage| {
            coverage
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(call_id)
        })
}

fn refused(reason: impl std::fmt::Display) -> ToolError {
    ToolError::Rejected(format!(
        "Managed write boundary: {reason}. No unrestricted command was started; use native apply_patch for managed source changes."
    ))
}

pub(super) async fn prepare(
    mut command: SandboxCommand,
    original_argv: &[String],
    environment: &TurnEnvironment,
    ctx: &ToolCtx,
) -> Result<SandboxCommand, ToolError> {
    if !cfg!(windows) {
        return Ok(command);
    }
    if environment.environment.is_remote() {
        return Err(refused(
            "the selected remote executor has no verified managed-write launcher",
        ));
    }
    let cwd = command.cwd.to_abs_path().map_err(refused)?;
    let launcher = ctx
        .turn
        .config
        .codex_self_exe
        .clone()
        .or_else(|| std::env::current_exe().ok())
        .filter(|path| {
            path.is_absolute()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        })
        .ok_or_else(|| refused("the native launcher executable is unavailable"))?;
    let program = command.program.clone();
    let args = command.args.clone();
    let original = original_argv.to_vec();
    let env = command.env.clone();
    let request_cwd = cwd.as_path().to_path_buf();
    let (program, output) = crate::tools::run_blocking_command_analysis(move || {
        let program = native_executable(&program, &request_cwd, &env)
            .ok_or_else(|| refused("the exact Windows executable could not be resolved (batch files require the native shell)"))?;
        let output = build_output(&program, &args, &original, &request_cwd, &env)?;
        Ok::<_, ToolError>((program, output))
    }).await.map_err(refused)??;
    if let Some(path) = output.as_ref()
        && !ctx
            .turn
            .file_system_sandbox_policy()
            .can_write_path_with_cwd(path, cwd.as_path())
    {
        return Err(refused(
            "the requested build output is outside the active write permissions",
        ));
    }
    let mut args = vec!["--codex-managed-write-child".to_string()];
    match output {
        Some(path) => {
            let path = path
                .to_str()
                .ok_or_else(|| refused("non-Unicode output path"))?;
            args.extend(["--output".into(), path.into()]);
            // Keep compiler temporaries in the same admitted lane. The helper
            // creates it before starting the child, and does not reuse a path.
            for key in ["TMP", "TEMP"] {
                command
                    .env
                    .retain(|name, _| !name.eq_ignore_ascii_case(key));
                command.env.insert(key.into(), path.into());
            }
        }
        None => args.push("--read-only".into()),
    }
    args.push("--".into());
    args.push(
        program
            .to_str()
            .ok_or_else(|| refused("non-Unicode executable path"))?
            .into(),
    );
    args.append(&mut command.args);
    command.program = launcher.into_os_string();
    command.args = args;
    ctx.turn
        .extension_data
        .get_or_init(Coverage::default)
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(ctx.call_id.clone());
    Ok(command)
}

fn native_executable(
    program: &OsString,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let program = Path::new(program);
    let suffix = program.extension().is_none();
    let candidate = |path: PathBuf| {
        let path = if suffix {
            path.with_extension("exe")
        } else {
            path
        };
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        {
            return None;
        }
        let path =
            codex_utils_absolute_path::normalize_for_native_workdir(path.canonicalize().ok()?);
        path.is_file().then_some(path)
    };
    if program.is_absolute() || program.components().count() > 1 {
        return candidate(cwd.join(program));
    }
    if !matches!(program.components().next(), Some(Component::Normal(_))) {
        return None;
    }
    let path = env
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("path"));
    let mut roots = path.map(|(_, value)| value);
    let search = roots.next();
    if roots.next().is_some() {
        return None;
    }
    // Do not implicitly search the caller's source directory for a bare name.
    search.and_then(|path| {
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .find_map(|dir| candidate(dir.join(program)))
    })
}

fn build_output(
    program: &Path,
    effective: &[String],
    original: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<Option<PathBuf>, ToolError> {
    let Some(name) = program.file_stem().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let flag = match name.to_ascii_lowercase().as_str() {
        "rustc" => "--out-dir",
        "cargo"
            if effective
                .first()
                .is_some_and(|value| matches!(value.as_str(), "build" | "check" | "rustc")) =>
        {
            "--target-dir"
        }
        _ => return Ok(None),
    };
    let Some((_, submitted)) = original.split_first() else {
        return Ok(None);
    };
    if submitted != effective {
        // Never grant writes based on a shell's parsed or rewritten text.
        return Ok(None);
    }
    let mut output = None;
    let mut args = submitted.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let raw = if arg == flag {
            Some(
                args.next()
                    .ok_or_else(|| refused(format_args!("missing {flag} value")))?
                    .as_str(),
            )
        } else {
            arg.strip_prefix(flag)
                .and_then(|value| value.strip_prefix('='))
        };
        if let Some(raw) = raw
            && output.replace(raw).is_some()
        {
            return Err(refused(format_args!("multiple {flag} values")));
        }
    }
    if output.is_none() && flag == "--target-dir" {
        let mut inherited = env
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("CARGO_TARGET_DIR"));
        output = inherited.next().map(|(_, path)| path.as_str());
        if inherited.next().is_some() {
            return Err(refused(
                "ambiguous CARGO_TARGET_DIR in the launch environment",
            ));
        }
    }
    let Some(raw) = output else {
        return Ok(None);
    };
    let path = Path::new(raw);
    if raw.is_empty()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return Err(refused(format_args!("unsafe {flag} path")));
    }
    let path = cwd.join(path);
    let parent = path
        .parent()
        .ok_or_else(|| refused("build output has no parent"))?;
    let leaf = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name_is_plain(name))
        .ok_or_else(|| refused("invalid build output lane name"))?;
    let root = codex_git_utils::get_git_repo_root(cwd)
        .ok_or_else(|| refused("output authorization requires an identified checkout"))?;
    let root = codex_utils_absolute_path::normalize_for_native_workdir(
        root.canonicalize().map_err(refused)?,
    );
    let output_root = root.join("target");
    let metadata = std::fs::symlink_metadata(parent).map_err(refused)?;
    if !metadata.is_dir() || redirected(&metadata) {
        return Err(refused(
            "build output parent is not a regular non-redirected directory",
        ));
    }
    let parent = codex_utils_absolute_path::normalize_for_native_workdir(
        parent.canonicalize().map_err(refused)?,
    );
    if parent != output_root {
        return Err(refused(
            "the build output parent does not resolve to the authorized target directory",
        ));
    }
    Ok(Some(parent.join(leaf)))
}

fn name_is_plain(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && !matches!(
            name.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
        )
        && !["COM", "LPT"]
            .iter()
            .any(|prefix| name.to_ascii_uppercase().starts_with(*prefix))
}

#[cfg(windows)]
fn redirected(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn redirected(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

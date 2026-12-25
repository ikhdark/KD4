//! Owns admission of Cargo behind an execution wrapper.

use codex_shell_command::validation::ExecutionWrapper;
use codex_shell_command::validation::decode_execution_wrapper;

use super::AdmissionConfig;
use super::Launch;
use super::check;
use super::rejection::rejected;

const UNSUPPORTED_WRAPPER: &str = "Unsupported execution wrapper; use literal Cargo argv.";
const UNSUPPORTED_ENV_WRAPPER: &str = "Unsupported env wrapper; use literal Cargo argv.";

pub(super) fn check_wrapped_launch(
    binary: &str,
    args: &[String],
    launch: Launch<'_>,
    config: &mut AdmissionConfig,
) -> Result<(), String> {
    let Launch { cwd, env, .. } = launch;
    let start = match decode_execution_wrapper(binary, args) {
        ExecutionWrapper::Child(index) => index,
        ExecutionWrapper::NonExecution => return Ok(()),
        ExecutionWrapper::Opaque => {
            if args
                .iter()
                .any(|arg| arg.to_ascii_lowercase().contains("cargo"))
            {
                return Err(rejected(UNSUPPORTED_WRAPPER));
            }
            return Ok(());
        }
    };
    let mut child = env.clone();
    let mut child_cwd = cwd.to_path_buf();
    let mut index = 0;
    if binary == "exec" && args[..start].iter().any(|arg| arg == "-c") {
        child.clear();
    }
    let mut options = true;
    while binary == "env" && index < start {
        let arg = &args[index];
        if options && matches!(arg.as_str(), "-i" | "--ignore-environment" | "-") {
            child.clear();
            index += 1;
            continue;
        }
        if options
            && (matches!(arg.as_str(), "-u" | "--unset")
                || arg.starts_with("--unset=")
                || (arg.starts_with("-u") && arg.len() > 2))
        {
            let key = if let Some(key) = arg
                .strip_prefix("--unset=")
                .or_else(|| arg.strip_prefix("-u").filter(|key| !key.is_empty()))
            {
                key
            } else {
                index += 1;
                args.get(index)
                    .map(String::as_str)
                    .ok_or_else(|| rejected("env --unset has no name."))?
            };
            child.retain(|name, _| {
                if cfg!(windows) {
                    !name.eq_ignore_ascii_case(key)
                } else {
                    name != key
                }
            });
            index += 1;
            continue;
        }
        if options
            && (matches!(arg.as_str(), "-C" | "--chdir")
                || arg.starts_with("--chdir=")
                || (arg.starts_with("-C") && arg.len() > 2))
        {
            let path = if let Some(path) = arg
                .strip_prefix("--chdir=")
                .or_else(|| arg.strip_prefix("-C").filter(|path| !path.is_empty()))
            {
                path
            } else {
                index += 1;
                &args[index]
            };
            child_cwd = child_cwd.join(path);
            index += 1;
            continue;
        }
        if options && arg == "--" {
            options = false;
            index += 1;
            continue;
        }
        if let Some((key, value)) = arg.split_once('=') {
            options = false;
            if cfg!(windows) {
                child.retain(|name, _| !name.eq_ignore_ascii_case(key));
            }
            child.insert(key.to_string(), value.to_string());
            index += 1;
        } else if arg.starts_with('-') {
            return Err(rejected(UNSUPPORTED_ENV_WRAPPER));
        } else {
            break;
        }
    }
    check(&args[start..], Launch { cwd: &child_cwd, env: &child, ..launch.inner() }, config)
}

//! Owns resolution of a native executable that PowerShell would run.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::path::Prefix;

pub(super) fn env_value_ignore_ascii_case<'a>(
    env: &'a HashMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    let mut values = env.iter().filter(|(key, _)| key.eq_ignore_ascii_case(name));
    let (_, value) = values.next()?;
    values.next().is_none().then_some(value.as_str())
}

pub(super) fn resolve_direct_exe(command_name: &str, path: &str) -> Option<PathBuf> {
    let command_path = Path::new(command_name);
    if command_path.is_absolute() {
        // A rooted local executable already has a stable execution identity. UNC paths are remote
        // execution and deliberately remain in PowerShell.
        let is_local_disk = command_path.components().next().is_some_and(|component| {
            matches!(
                component,
                Component::Prefix(prefix)
                    if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            )
        });
        return is_local_disk.then(|| canonical_exe(command_path)).flatten();
    }

    if command_name.is_empty()
        || command_name.contains(['/', '\\', ':', '*', '?', '[', ']'])
        || matches!(command_name, "." | "..")
    {
        return None;
    }

    let executable_name = match command_path.extension().and_then(OsStr::to_str) {
        None => format!("{command_name}.exe"),
        Some(extension) if extension.eq_ignore_ascii_case("exe") => command_name.to_owned(),
        Some(_) => return None,
    };

    find_exe_on_path(&executable_name, path, |_| false)
}

/// The first executable of this name on the PATH, unless a directory up to there is `shadowed`.
fn find_exe_on_path(executable_name: &str, path: &str, shadowed: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    for directory in std::env::split_paths(OsStr::new(path)) {
        // Relative and empty PATH entries depend on cwd and Windows search behavior. Do not claim
        // equivalence for them; PowerShell still handles the invocation.
        if directory.as_os_str().is_empty() || !directory.is_absolute() || shadowed(&directory) {
            return None;
        }
        let candidate = directory.join(executable_name);
        if candidate.is_file() {
            return canonical_exe(&candidate);
        }
    }
    None
}

/// The canonical executable that a command name of a script stands for. `None` if the name can stand
/// for a script, which PowerShell prefers in the same directory and which leaves no process of its
/// own, or if that cannot be told. An alias or a function is not seen here. `folder` is where the
/// command runs.
pub fn unshadowed_native_executable(
    command_name: &str,
    folder: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let is_exe = command_name.to_ascii_lowercase().ends_with(".exe");
    if command_name.contains(['/', '\\']) {
        // Without its extension, a script beside the executable can be meant.
        return is_exe.then(|| canonical_exe(&folder.join(command_name))).flatten();
    }
    let stem = if is_exe { &command_name[..command_name.len() - ".exe".len()] } else { command_name };
    let extensions = env_value_ignore_ascii_case(env, "PATHEXT")?.split(';')
        .filter(|extension| !extension.eq_ignore_ascii_case(".exe"));
    let others = extensions.chain([".ps1", ""]).map(|extension| format!("{stem}{extension}")).collect::<Vec<_>>();
    find_exe_on_path(&format!("{stem}.exe"), env_value_ignore_ascii_case(env, "PATH")?, |directory| {
        others.iter().any(|other| directory.join(other).is_file())
    })
}

/// Resolve a native utility against this launch's cwd/environment and compare it
/// with the independently resolved host utility. Never cache this filesystem proof.
/// Script wrappers and ambiguous search state cannot establish readonly authority.
pub(crate) fn trusted_native_executable(
    executable: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let trusted = resolve_host_native_executable(executable)?;
    native_executable_against_trusted(executable, cwd, env, &trusted)
}

pub(crate) fn trusted_native_executable_matching(
    executable: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    accepts_filename: impl FnOnce(&str) -> bool,
) -> Option<PathBuf> {
    let trusted = resolve_host_native_executable(executable)?;
    if !accepts_filename(trusted.file_name()?.to_str()?) {
        return None;
    }
    native_executable_against_trusted(executable, cwd, env, &trusted)
}

fn resolve_host_native_executable(executable: &str) -> Option<PathBuf> {
    let filename = Path::new(executable).file_name()?.to_str()?;
    let host_path = std::env::var("PATH").ok()?;
    resolve_direct_exe(filename, &host_path)
}

pub(super) fn native_executable_against_trusted(
    executable: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    trusted: &Path,
) -> Option<PathBuf> {
    let (path, pathext) = if Path::new(executable).is_absolute() {
        (None, None)
    } else {
        (
            env_value_ignore_ascii_case(env, "PATH"),
            env_value_ignore_ascii_case(env, "PATHEXT"),
        )
    };
    native_executable_against_trusted_with_search(executable, cwd, path, pathext, trusted)
}

pub(super) fn native_executable_against_trusted_with_search(
    executable: &str,
    cwd: &Path,
    path: Option<&str>,
    pathext: Option<&str>,
    trusted: &Path,
) -> Option<PathBuf> {
    let requested = Path::new(executable);
    let filename = requested.file_name()?.to_str()?;
    let path = if requested.is_absolute() { "" } else { path? };
    let resolved = resolve_direct_exe(executable, path)?;
    if !same_windows_path(trusted, &resolved) || !cwd.is_absolute() {
        return None;
    }
    if !requested.is_absolute() {
        // Native pipe and PTY launchers have different search details. Reject
        // cwd/application-directory and script-extension shadows rather than
        // assuming that PATH-only .exe resolution proves both launchers agree.
        let stem = requested.file_stem()?.to_str()?;
        let mut directories = vec![cwd.to_path_buf()];
        directories.push(std::env::current_exe().ok()?.parent()?.to_path_buf());
        for directory in directories {
            let candidate = directory.join(stem).with_extension("exe");
            if candidate.is_file()
                && canonical_exe(&candidate)
                    .is_none_or(|candidate| !same_windows_path(&candidate, trusted))
            {
                return None;
            }
        }
        let pathext = pathext?;
        for directory in std::env::split_paths(OsStr::new(path)) {
            if directory.as_os_str().is_empty() || !directory.is_absolute() {
                return None;
            }
            let candidate = directory.join(filename);
            if candidate.is_file() {
                return canonical_exe(&candidate)
                    .filter(|candidate| same_windows_path(candidate, trusted));
            }
            if requested.extension().is_none() {
                // Mirror the PTY extension search as well as the pipe launcher's
                // .exe lookup. A script/custom extension winning either is opaque.
                for extension in pathext.split(';') {
                    let extension = extension.strip_prefix('.')?;
                    if extension.is_empty() || !extension.bytes().all(|ch| ch.is_ascii_alphanumeric()) {
                        return None;
                    }
                    let candidate = candidate.with_extension(extension);
                    if candidate.is_file() {
                        return canonical_exe(&candidate)
                            .filter(|candidate| same_windows_path(candidate, trusted));
                    }
                }
            }
        }
        return None;
    }
    Some(resolved)
}

pub(super) fn canonical_exe(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    (canonical.is_file()
        && canonical
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")))
    .then_some(canonical)
}

pub(super) fn same_windows_path(left: &Path, right: &Path) -> bool {
    // Callers supply canonical paths. Do not fold case (Windows directories can
    // be case-sensitive) or use a lossy Unicode conversion in an identity proof.
    left.as_os_str() == right.as_os_str()
}

pub(super) fn uses_legacy_windows_native_arguments(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "cmd.exe" | "cscript.exe" | "find.exe" | "sqlcmd.exe" | "wscript.exe"
            )
        })
}

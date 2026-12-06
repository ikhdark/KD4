//! Direct Windows compiler setup used by the native build owner. Mirrors
//! KD4's scripts/build/rust_tool_env.py without starting its sccache daemon.
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

fn leaf_is_sccache(value: &OsStr) -> bool {
    Path::new(value)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("sccache"))
}

pub fn compiler_env(command: &mut Command) {
    command.env("RUSTUP_AUTO_INSTALL", "0");
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
        let configured =
            env::var_os(wrapper).or_else(|| env::var_os(format!("CARGO_BUILD_{wrapper}")));
        if configured.as_deref().is_none_or(leaf_is_sccache) {
            // Empty is a Cargo override; removing the variable is not.
            command.env(wrapper, "");
        }
    }
    if !matches!(
        env::var("CI")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "" | "0" | "false" | "no"
    ) {
        return;
    }
    if env::var_os("CARGO_NET_GIT_FETCH_WITH_CLI").is_none_or(|v| v.is_empty()) {
        command.env("CARGO_NET_GIT_FETCH_WITH_CLI", "true");
    }
    if let Some(linker) = linker() {
        for arch in ["X86_64", "AARCH64"] {
            let key = format!("CARGO_TARGET_{arch}_PC_WINDOWS_MSVC_LINKER");
            if env::var_os(&key).is_none_or(|v| v.is_empty()) {
                command.env(key, &linker);
            }
        }
    }
}

fn linker() -> Option<PathBuf> {
    let names = {
        let mut names = vec![OsString::from("lld-link")];
        let extensions = env::var("PATHEXT").unwrap_or_default();
        let extensions = if extensions.is_empty() {
            ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC"
        } else {
            &extensions
        };
        names.extend(
            extensions
                .split(';')
                .map(|entry| entry.trim_end_matches('.'))
                .filter(|entry| !entry.is_empty())
                .map(|entry| OsString::from(format!("lld-link{entry}"))),
        );
        names
    };
    let mut folders = Vec::new();
    if let Some(path) = env::var_os("PATH").filter(|v| !v.is_empty()) {
        if env::var_os("NODEFAULTCURRENTDIRECTORYINEXEPATH").is_none()
            && let Ok(cwd) = env::current_dir()
        {
            folders.push(cwd);
        }
        folders.extend(env::split_paths(&path));
    }
    for folder in folders {
        for name in &names {
            let candidate = folder.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let scoop = Path::new("apps/llvm/current/bin/lld-link.exe");
    env::var_os("SCOOP")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join(scoop))
        .into_iter()
        .chain(
            env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(|v| PathBuf::from(v).join("scoop").join(scoop)),
        )
        .chain(std::iter::once(PathBuf::from(
            "C:/Program Files/LLVM/bin/lld-link.exe",
        )))
        .find(|path| path.is_file())
}

pub fn kd4_root(kdr: &Path) -> PathBuf {
    let parent = kdr.parent().unwrap_or(kdr);
    let primary = parent.join("KD4");
    if primary.is_dir() {
        primary
    } else {
        parent.join("kd4")
    }
}

pub fn toolchain(kd4: &Path) -> std::io::Result<String> {
    let path = kd4.join("codex-rs/rust-toolchain.toml");
    let raw = std::fs::read_to_string(&path)?;
    let mut inside = false;
    for line in raw.lines() {
        let line = line.split('#').next().unwrap().trim();
        if line.starts_with('[') {
            inside = line == "[toolchain]";
        } else if inside
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == "channel"
        {
            let value = value.trim();
            let parsed = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .filter(|v| {
                    !v.is_empty()
                        && v.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                });
            if let Some(channel) = parsed {
                return Ok(channel.to_owned());
            }
            break;
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("invalid toolchain channel in {}", path.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sccache_wrappers_are_reset() {
        assert!(leaf_is_sccache(OsStr::new(r"C:\llvm\wrapper\SCCACHE.exe")));
        assert!(!leaf_is_sccache(OsStr::new(r"C:\llvm\wrapper\rustc.exe")));
    }
}

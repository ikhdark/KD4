#[cfg(windows)]
use std::io;
#[cfg(windows)]
use std::path::Path;
#[cfg(windows)]
use std::process::Command;

// Keep this in sync with CODEX_CORE_APPLY_PATCH_ARG1 without linking the dispatcher crate.
#[cfg(windows)]
const PATCH_DISPATCH_FLAG: &str = "--codex-run-as-apply-patch";

#[cfg(windows)]
fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("apply_patch: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(windows)]
fn run() -> io::Result<i32> {
    // The portable bundle has codex-path/{apply_patch,applypatch}.exe beside bin/.
    // Resolve relative to the shim, never the caller's (possibly UNC) directory.
    let alias_path = std::env::current_exe()?;
    let package_root = alias_path
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("could not locate the package root"))?;
    let bin_dir = package_root.join("bin");
    let cli = bin_dir.join("codex.exe");
    let app_server = bin_dir.join("codex-app-server.exe");

    // Each supported package variant contains exactly one of these entrypoints.
    let entrypoint = match (cli.try_exists()?, app_server.try_exists()?) {
        (true, false) => cli,
        (false, true) => app_server,
        (true, true) => {
            return Err(io::Error::other(format!(
                "ambiguous package entrypoint in {}",
                bin_dir.display()
            )));
        }
        (false, false) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("missing package entrypoint in {}", bin_dir.display()),
            ));
        }
    };

    // status() inherits stdin, stdout, stderr, and the working directory.
    let status = Command::new(entrypoint)
        .arg(PATCH_DISPATCH_FLAG)
        .args(std::env::args_os().skip(1))
        .status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(not(windows))]
fn main() {
    eprintln!("codex-windows-patch-alias is only supported on Windows");
    std::process::exit(1);
}

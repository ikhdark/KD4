//! Owns how the private copy of a checkout gets the installed Node packages, which Git ignores. Each
//! package is a link to the installed one, but a package of the project itself leads to its copy.

use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use super::LIST_LIMIT;
use crate::operations::GitCommandControl;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::run_git_output;

const FOLDER: &str = "node_modules";
/// Here pnpm keeps the packages. Every other hidden folder is a cache, and a run may write to it.
const PNPM_STORE: &str = ".pnpm";
const COMMANDS: &str = ".bin";
const MAX_LINKS: usize = 20_000;
/// A launcher or a list of packages.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// The package folders that the copy has links in, one on each line.
fn record(directory: &Path) -> PathBuf {
    directory.join("linked-packages")
}

/// Removes the links, never what they lead to. Git would write through one that is left.
pub(super) fn unlink(directory: &Path, copy: &Path) -> Result<(), String> {
    let record = record(directory);
    let folders = match std::fs::read_to_string(&record) {
        Ok(folders) => folders,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    for folder in folders.lines() {
        let folder = copy.join(folder);
        if folder.symlink_metadata().is_ok() {
            std::fs::remove_dir_all(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        }
    }
    std::fs::remove_file(record).map_err(|error| error.to_string())
}

pub(super) fn link(directory: &Path, source: &Path, copy: &Path, control: &GitCommandControl) -> Result<(), String> {
    let ignored = read_git(
        source, &["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z"], LIST_LIMIT, control,
    )?;
    let folders = ignored.split_terminator('\0').filter_map(|path| path.strip_suffix('/'))
        .filter(|folder| folder.rsplit('/').next() == Some(FOLDER))
        // A folder of the snapshot has its own files, and without its parent nothing can use it.
        .filter(|folder| {
            let target = copy.join(folder);
            target.symlink_metadata().is_err() && target.parent().is_some_and(Path::is_dir)
        })
        .collect::<Vec<_>>();
    if folders.is_empty() {
        return Ok(());
    }
    // First, so that an interrupted start leaves no unknown link.
    std::fs::write(record(directory), folders.join("\n")).map_err(|error| error.to_string())?;
    let real = std::fs::canonicalize(source).map_err(|error| error.to_string())?;
    let mut links = Vec::new();
    for folder in folders {
        mirror(&source.join(folder), &copy.join(folder), &real, copy, &mut links)
            .map_err(|error| format!("{folder}: {error}"))?;
    }
    create(directory, &links, control)
}

/// Makes `to` a real folder, with a link for each package in `from`.
fn mirror(
    from: &Path, to: &Path, checkout: &Path, copy: &Path, links: &mut Vec<(PathBuf, PathBuf)>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (name, kind, here) = (entry.file_name(), entry.file_type()?, to.join(entry.file_name()));
        let name = name.to_string_lossy();
        // A junction counts as a symbolic link here.
        if kind.is_symlink() {
            let Ok(target) = std::fs::canonicalize(entry.path()) else { continue };
            let own = target.strip_prefix(checkout).ok()
                .filter(|inside| !inside.components().any(|part| part.as_os_str() == FOLDER));
            links.push((here, own.map_or_else(|| target.clone(), |inside| copy.join(inside))));
        } else if kind.is_dir() && (name.starts_with('@') || name == COMMANDS) {
            mirror(&entry.path(), &here, checkout, copy, links)?;
        } else if kind.is_dir() && (!name.starts_with('.') || name == PNPM_STORE) {
            links.push((here, entry.path()));
        } else if kind.is_file() && entry.metadata()?.len() <= MAX_FILE_BYTES {
            std::fs::copy(entry.path(), here)?;
        }
        if links.len() > MAX_LINKS {
            return Err(std::io::Error::other("too many installed packages for a private copy"));
        }
    }
    Ok(())
}

/// A junction needs no privilege, unlike a symbolic link. The command interpreter makes them, all in
/// one process.
fn create(directory: &Path, links: &[(PathBuf, PathBuf)], control: &GitCommandControl) -> Result<(), String> {
    let word = |path: &Path| {
        let path = path.to_string_lossy().replace('/', "\\");
        let path = path.strip_prefix(r"\\?\").unwrap_or(&path).replace('%', "%%");
        if path.contains('"') { Err(format!("cannot link {path}")) } else { Ok(format!("\"{path}\"")) }
    };
    let mut script = String::from("@chcp 65001 >nul\r\n");
    for (link, target) in links {
        script += &format!("@mklink /J {} {} >nul || exit /b 1\r\n", word(link)?, word(target)?);
    }
    let file = tempfile::Builder::new().suffix(".cmd").tempfile_in(directory).map_err(|error| error.to_string())?;
    std::fs::write(file.path(), script).map_err(|error| error.to_string())?;
    // The interpreter cannot read a file that is open for writing here.
    let path = file.into_temp_path();
    let mut command = Command::new("cmd.exe");
    command.raw_arg(format!("/d /s /c \"{}\"", word(&path)?));
    let output = run_git_output(command, 64 * 1024, control, None).map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("installed packages could not be linked: {}", git_diagnostic(&output.stderr)));
    }
    Ok(())
}

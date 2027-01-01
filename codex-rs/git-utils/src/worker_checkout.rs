//! Gives a worker a checkout of its own with the files as they are now, and takes its changes out
//! as a patch.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::DISABLED_HOOKS_PATH;
use crate::operations::DEFAULT_GIT_OUTPUT_LIMIT;
use crate::operations::GitCommandControl;
use crate::operations::configure_git_read;
use crate::operations::read::git_diagnostic;
use crate::operations::read::strip_git_line_ending;
use crate::operations::run_git_output;

/// A large repository is read and written once in full.
const LIMIT: Duration = Duration::from_secs(5 * 60);
/// Throwaway files, among them these checkouts.
const SCRATCH: &str = ".local/scratch";
/// The commit only holds the copied files. No branch names it, so Git drops it later.
const MESSAGE: &str = "Files that a worker starts from";
const CONFIG: [(&str, &str); 5] = [
    ("core.hooksPath", DISABLED_HOOKS_PATH),
    ("core.longpaths", "true"),
    ("core.fsmonitor", "false"),
    ("user.name", "worker checkout"),
    ("user.email", "worker@localhost"),
];

#[derive(Clone, Debug)]
pub struct WorkerCheckout {
    source: PathBuf,
    folder: PathBuf,
    base: String,
}

/// What a worker changed in its checkout.
#[derive(Clone, Debug)]
pub enum WorkerPatch {
    Empty,
    /// Nothing was applied. `conflict` is what Git says when the patch no longer fits.
    Written { file: PathBuf, conflict: Option<String> },
}

fn git(
    dir: &Path, index: Option<&Path>, args: &[&str], control: &GitCommandControl,
) -> Result<std::process::Output, String> {
    let mut command = Command::new(crate::git_executable());
    configure_git_read(&mut command, dir, index, &CONFIG);
    command.args(args);
    run_git_output(command, DEFAULT_GIT_OUTPUT_LIMIT, control, None).map_err(|error| format!("git {}: {error}", args[0]))
}

fn line(dir: &Path, index: Option<&Path>, args: &[&str], control: &GitCommandControl) -> Result<String, String> {
    let output = git(dir, index, args, control)?;
    if !output.status.success() {
        return Err(format!("git {}: {}", args[0], git_diagnostic(&output.stderr)));
    }
    let text = String::from_utf8(output.stdout).map_err(|_| format!("git {}: expected UTF-8", args[0]))?;
    Ok(strip_git_line_ending(&text).to_owned())
}

/// Everything that Git does not ignore, except scratch files. Git refuses to exclude a path that
/// it ignores already.
fn add_all(dir: &Path, index: Option<&Path>, control: &GitCommandControl) -> Result<(), String> {
    let ignored = git(dir, index, &["check-ignore", "--quiet", SCRATCH], control)?.status.success();
    let exclude = format!(":(exclude){SCRATCH}");
    let mut args = vec!["add", "--all", "--", "."];
    if !ignored {
        args.push(&exclude);
    }
    line(dir, index, &args, control).map(drop)
}

impl WorkerCheckout {
    /// The live index is not touched. `folder` must not exist yet.
    pub fn create(source: &Path, folder: &Path) -> Result<Self, String> {
        let control = GitCommandControl::ending_after(LIMIT);
        let git_dir = PathBuf::from(line(source, None, &["rev-parse", "--absolute-git-dir"], &control)?);
        let name = folder.file_name().map(|name| name.to_string_lossy().into_owned()).ok_or("the folder has no name")?;
        let index = git_dir.join(format!("worker-{name}.index"));
        let base = (|| {
            line(source, Some(&index), &["read-tree", "HEAD"], &control)?;
            add_all(source, Some(&index), &control)?;
            let tree = line(source, Some(&index), &["write-tree"], &control)?;
            line(source, None, &["commit-tree", &tree, "-p", "HEAD", "-m", MESSAGE], &control)
        })();
        // It can only be missing. A leftover is overwritten by the next one of this name.
        drop(std::fs::remove_file(&index));
        let base = base?;
        if let Some(parent) = folder.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let target = folder.to_string_lossy();
        line(source, None, &["worktree", "add", "--quiet", "--detach", &target, &base], &control)?;
        Ok(Self { source: source.to_path_buf(), folder: folder.to_path_buf(), base })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Writes what differs from the start, and asks whether it still fits the source checkout.
    pub fn write_patch(&self, file: &Path) -> Result<WorkerPatch, String> {
        let control = GitCommandControl::ending_after(LIMIT);
        add_all(&self.folder, None, &control)?;
        let output = format!("--output={}", file.display());
        line(&self.folder, None, &["diff", "--cached", "--binary", "--no-ext-diff", &output, &self.base], &control)?;
        if std::fs::metadata(file).map_err(|error| error.to_string())?.len() == 0 {
            std::fs::remove_file(file).map_err(|error| error.to_string())?;
            return Ok(WorkerPatch::Empty);
        }
        let checked = git(&self.source, None, &["apply", "--check", &file.to_string_lossy()], &control)?;
        let conflict = (!checked.status.success()).then(|| git_diagnostic(&checked.stderr));
        Ok(WorkerPatch::Written { file: file.to_path_buf(), conflict })
    }

    /// Only after nothing in the folder is needed any more.
    pub fn remove(&self) -> Result<(), String> {
        let control = GitCommandControl::ending_after(LIMIT);
        line(&self.source, None, &["worktree", "remove", "--force", &self.folder.to_string_lossy()], &control).map(drop)
    }
}

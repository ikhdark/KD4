//! Owns the one private copy of a checkout, in which a command can run on the files of a snapshot.

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use super::LIST_LIMIT;
use super::Snapshots;
use super::Tree;
use super::packages;
use super::store;
use crate::operations::GitCommandControl;
use crate::operations::configure_git_read;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::strip_git_line_ending;
use crate::operations::run_git_output;

/// The first time it writes every file.
const WRITE_LIMIT: Duration = Duration::from_secs(5 * 60);
/// What decides how Git writes text files.
const TEXT_SETTINGS: &str = r"^core\.(autocrlf|eol|ignorecase|symlinks|longpaths)$";
const IN_USE: &str = "another call or session uses the private copy of this checkout";

/// The right to use the private copy, until it is dropped.
pub struct CopyLease {
    _lock: File,
    snapshots: Snapshots,
}

impl Snapshots {
    pub fn copy_folder(&self) -> PathBuf {
        self.directory.join("copy")
    }

    /// Refuses while another call or session has it.
    pub fn lease_copy(&self) -> Result<CopyLease, String> {
        let lock = File::options().create(true).write(true).truncate(false)
            .open(self.directory.join(store::COPY_LOCK)).map_err(|error| error.to_string())?;
        lock.try_lock().map_err(|_| IN_USE.to_owned())?;
        self.objects()?.remove_earlier_builds(&self.directory);
        Ok(CopyLease { _lock: lock, snapshots: self.clone() })
    }
}

impl CopyLease {
    pub fn root(&self) -> PathBuf {
        self.snapshots.copy_folder()
    }

    /// Where a build in the copy leaves its artifacts. They last from one run to the next.
    pub fn build_folder(&self) -> Result<PathBuf, String> {
        Ok(self.snapshots.objects()?.build_folder(&self.snapshots.directory))
    }

    fn git(&self, args: &[&str], control: &GitCommandControl) -> Result<String, String> {
        git(&self.root(), &self.snapshots.config, args, control)
    }

    /// Gives the copy the files of the snapshot. Unchanged files keep their time and ignored ones
    /// stay, so that a build continues from the last one.
    pub fn check_out(&self, tree: &Tree) -> Result<(), String> {
        let control = GitCommandControl::ending_after(WRITE_LIMIT);
        let snapshots = &self.snapshots;
        let root = self.root();
        packages::unlink(&snapshots.directory, &root)?;
        let repository = snapshots.directory.join("copy.git");
        if !repository.join("HEAD").is_file() {
            self.create(&repository, &control)?;
        }
        let objects = snapshots.objects()?;
        // Git reads this file by lines that end with LF alone, and with `/` on every platform.
        let alternates = objects.readable.iter()
            .map(|folder| folder.to_string_lossy().replace('\\', "/") + "\n").collect::<String>();
        std::fs::write(repository.join("objects/info/alternates"), alternates).map_err(|error| error.to_string())?;
        // A build script can ask for the commit. A repository without one has none to give.
        if let Ok(head) = read_git(&snapshots.root, &["rev-parse", "--verify", "HEAD^{commit}"], 1024, &control) {
            self.git(&["update-ref", "--no-deref", "HEAD", strip_git_line_ending(&head)], &control)?;
        }
        // The command that ran here before can have changed files of the project or left new ones.
        self.remove_left_files(&root, &control)?;
        self.git(&["read-tree", "--reset", "-u", &tree.0], &control)?;
        self.git(&["checkout-index", "--all", "--force", "--index", "--quiet"], &control)?;
        packages::link(&snapshots.directory, &snapshots.root, &root, &control)
    }

    fn create(&self, repository: &Path, control: &GitCommandControl) -> Result<(), String> {
        let (root, source) = (self.root(), &self.snapshots.root);
        std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
        let format = read_git(source, &["rev-parse", "--show-object-format"], 1024, control)?;
        let settings = read_settings(source, control)?;
        let format = format!("--object-format={}", strip_git_line_ending(&format));
        let separate = format!("--separate-git-dir={}", repository.display());
        self.git(&["init", "--quiet", "--template=", &format, &separate], control)?;
        std::fs::create_dir_all(repository.join("objects/info")).map_err(|error| error.to_string())?;
        for (key, value) in settings {
            self.git(&["config", &key, &value], control)?;
        }
        Ok(())
    }

    fn remove_left_files(&self, root: &Path, control: &GitCommandControl) -> Result<(), String> {
        let left = self.git(&["ls-files", "--others", "--exclude-standard", "-z"], control)?;
        let real = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
        for path in left.split_terminator('\0').filter(|path| !path.ends_with('/')) {
            let file = root.join(path);
            // Never through a link that leads out of the copy.
            let inside = file.parent().and_then(|parent| std::fs::canonicalize(parent).ok())
                .is_some_and(|parent| parent.starts_with(&real));
            if inside {
                std::fs::remove_file(&file).map_err(|error| format!("{path}: {error}"))?;
            }
        }
        Ok(())
    }
}

fn read_settings(source: &Path, control: &GitCommandControl) -> Result<Vec<(String, String)>, String> {
    let output = crate::operations::read::read_git_command(
        source, &["config", "--null", "--get-regexp", TEXT_SETTINGS], 64 * 1024, control,
    )?;
    // Exit code 1 means that none of them is set.
    let text = String::from_utf8(output.stdout).map_err(|_| "Git settings must be UTF-8")?;
    Ok(text.split_terminator('\0').filter_map(|entry| entry.split_once('\n'))
        .map(|(key, value)| (key.to_owned(), value.to_owned())).collect())
}

/// Git in the private copy, which has an index of its own.
fn git(
    root: &Path, config: &[(String, &'static str)], args: &[&str], control: &GitCommandControl,
) -> Result<String, String> {
    let mut command = Command::new(crate::git_executable());
    configure_git_read(&mut command, root, None, config);
    store::harden(&mut command);
    command.args(args);
    let output = run_git_output(command, LIST_LIMIT, control, None).map_err(|error| format!("private copy: {error}"))?;
    if !output.status.success() {
        return Err(format!("private copy ({}): {}", args[0], git_diagnostic(&output.stderr)));
    }
    String::from_utf8(output.stdout).map_err(|_| "private copy requires UTF-8 paths".into())
}

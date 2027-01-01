//! Owns snapshots of a checkout's files, kept in a private object store outside the repository.
//! Git reads the repository for them, but its index, objects and refs are never written.

mod packages;
mod private_copy;
mod store;

use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use serde::Deserialize;
use serde::Serialize;

use crate::operations::GitCommandControl;
use crate::operations::configure_git_read;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::strip_git_line_ending;
use crate::operations::run_git_output;
use crate::private_index::copy_index_into;
pub use private_copy::CopyLease;
pub use store::folder;
pub use store::remove_unused;
use store::Objects;

const LIST_LIMIT: usize = 32 * 1024 * 1024;
const FILE_LIMIT: usize = 8 * 1024 * 1024;
/// A new file above this size is a dump or an artifact, not source.
const LARGE_FILE: u64 = 16 * 1024 * 1024;
const MAX_NEW_FILES: usize = 20_000;
const RETRY_AFTER: Duration = Duration::from_millis(200);
/// Longer than any check runs.
const WRITTEN_WITHIN: Duration = Duration::from_secs(3 * 60 * 60);

/// The files of a checkout at one moment, as Git stores them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tree(String);

/// A snapshot, and when its newest files were written.
#[derive(Clone)]
pub struct Taken {
    pub tree: Tree,
    written: Arc<Vec<(String, SystemTime)>>,
}

impl Taken {
    /// The files written in this period. Taking a snapshot lasts, so it can hold content that is newer
    /// than the request for it.
    pub fn written(&self, period: std::ops::RangeInclusive<SystemTime>) -> impl Iterator<Item = &String> {
        self.written.iter().filter(move |(_, at)| period.contains(at)).map(|(path, _)| path)
    }
}

/// How a file differs in the later one of two snapshots.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Added,
    Changed,
    Removed,
}

/// The snapshots of one checkout.
#[derive(Clone)]
pub struct Snapshots {
    root: PathBuf,
    directory: PathBuf,
    /// Of the KD4 home, if it lies in the checkout. It holds sessions and these snapshots.
    excluded: Option<String>,
    live_index: PathBuf,
    repository_objects: PathBuf,
    config: Arc<Vec<(String, &'static str)>>,
    taking: Arc<Taking>,
}

/// One snapshot at a time. Whoever waits for its turn meanwhile can share the next one.
#[derive(Default)]
struct Taking {
    started: AtomicU64,
    /// The last snapshot, with its number in the order of their starts.
    last: Mutex<Option<(u64, Taken)>>,
    /// What the index of the repository was like when its files were last compared with the kept one.
    live_seen: Mutex<Option<(SystemTime, u64)>>,
}

impl Snapshots {
    /// `root` is the top folder of a checkout. Blocks on Git, as everything here does.
    pub fn open(home: &Path, root: &Path) -> Result<Self, String> {
        let control = GitCommandControl::new();
        let located = read_git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-path", "index", "--git-path", "objects"],
            64 * 1024,
            &control,
        )?;
        let mut located = located.lines().map(strip_git_line_ending).map(PathBuf::from);
        let (Some(live_index), Some(repository_objects)) = (located.next(), located.next()) else {
            return Err("Git did not name its index and objects".into());
        };
        let mut config = crate::filter_config::disabled_filter_config(root, &control)?;
        config.extend(store::CONFIG.map(|(key, value)| (key.to_owned(), value)));
        let real = |path: &Path| std::fs::canonicalize(path).map_err(|error| error.to_string());
        let excluded = match real(home)?.strip_prefix(real(root)?) {
            Ok(inside) if inside.as_os_str().is_empty() => return Err("the KD4 home is the checkout itself".into()),
            Ok(inside) => Some(inside.to_string_lossy().replace('\\', "/").to_lowercase() + "/"),
            Err(_) => None,
        };
        let directory = store::directory(home, root);
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        Ok(Self {
            root: root.to_path_buf(), directory, excluded, live_index, repository_objects, config: Arc::new(config), taking: Arc::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where the caller can keep what it knows about the snapshots. It lasts as long as they do.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Every tracked file and every new one that Git does not ignore, except large new ones.
    pub fn take(&self) -> Result<Taken, String> {
        let requested = self.taking.started.load(Ordering::SeqCst);
        let mut last = self.taking.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, taken)) = last.as_ref().filter(|(started, _)| *started > requested) {
            return Ok(taken.clone());
        }
        let number = self.taking.started.fetch_add(1, Ordering::SeqCst) + 1;
        let taken = self.read_files()?;
        *last = Some((number, taken.clone()));
        Ok(taken)
    }

    fn read_files(&self) -> Result<Taken, String> {
        let objects = self.objects()?;
        store::mark_used(&self.directory).map_err(|error| error.to_string())?;
        // The kept index already knows the changed files.
        let kept = objects.kept_index(&self.directory);
        if kept.is_file() {
            match self.read_from(&kept, &objects) {
                Ok(taken) => return Ok(taken),
                // It can name an object that the repository has lost, and a file can be locked for a moment.
                Err(_) => std::thread::sleep(RETRY_AFTER),
            }
        }
        self.read_from(&self.live_index, &objects)
    }

    fn read_from(&self, source: &Path, objects: &Objects) -> Result<Taken, String> {
        let control = GitCommandControl::new();
        let scratch = tempfile::tempdir_in(&self.directory).map_err(|error| error.to_string())?;
        let index = copy_index_into(source, scratch.path())
            .map_err(|error| format!("cannot copy the Git index: {error}"))?;
        let git = SnapshotGit { alternates: &objects.for_writing, ..self.git(objects, &index, &control) };
        git.text(&["add", "--update"], None)?;
        let untracked = git.text(&["ls-files", "--others", "--exclude-standard", "-z"], None)?;
        // A name that ends with a slash is another repository inside of this one.
        let mut new = untracked.split_terminator('\0').filter(|path| !path.ends_with('/'))
            .filter(|path| !self.excluded.as_ref().is_some_and(|home| path.to_lowercase().starts_with(home)))
            .filter(|path| std::fs::metadata(self.root.join(path)).is_ok_and(|file| file.len() <= LARGE_FILE))
            .collect::<Vec<_>>();
        let tracked = self.tracked_since(&git, objects, &control)?;
        new.extend(tracked.iter().map(String::as_str));
        if new.len() > MAX_NEW_FILES {
            return Err(format!("{} new files are too many for a snapshot", new.len()));
        }
        if !new.is_empty() {
            let paths = new.iter().flat_map(|path| path.bytes().chain([0])).collect::<Vec<_>>();
            // A file can be gone again by now.
            git.text(&["update-index", "--add", "--remove", "-z", "--stdin"], Some(&paths))?;
        }
        let tree = git.tree()?;
        let written = Arc::new(recently_written(&git.text(&["ls-files", "--debug", "-z"], None)?));
        // Another process can have replaced it. Each of them is complete by itself.
        std::fs::rename(&index, objects.kept_index(&self.directory)).map_err(|error| error.to_string())?;
        Ok(Taken { tree, written })
    }

    /// Files that the repository tracks by now and that the kept index lacks, because they match a rule
    /// for ignored files or are large.
    fn tracked_since(
        &self, kept: &SnapshotGit<'_>, objects: &Objects, control: &GitCommandControl,
    ) -> Result<Vec<String>, String> {
        let live = std::fs::metadata(&self.live_index).ok()
            .and_then(|index| Some((index.modified().ok()?, index.len())));
        let mut seen = self.taking.live_seen.lock().unwrap_or_else(PoisonError::into_inner);
        if live.is_none() || *seen == live {
            return Ok(Vec::new());
        }
        let list = |git: &SnapshotGit<'_>| git.text(&["ls-files", "-z"], None);
        let (known, tracked) = (list(kept)?, list(&self.git(objects, &self.live_index, control))?);
        let known = known.split_terminator('\0').collect::<std::collections::HashSet<_>>();
        *seen = live;
        Ok(tracked.split_terminator('\0')
            .filter(|path| !known.contains(path) && self.root.join(path).is_file())
            .map(str::to_owned).collect())
    }

    /// The files that differ, with `/` and relative to the checkout.
    pub fn changes(&self, earlier: &Tree, later: &Tree) -> Result<Vec<(String, FileChange)>, String> {
        if earlier == later {
            return Ok(Vec::new());
        }
        let control = GitCommandControl::new();
        let objects = self.objects()?;
        let text = self.git(&objects, &self.live_index, &control).text(
            &["diff-tree", "-r", "-z", "--no-renames", "--name-status", &earlier.0, &later.0], None,
        )?;
        let mut fields = text.split_terminator('\0');
        let mut changes = Vec::new();
        while let Some((status, path)) = fields.next().zip(fields.next()) {
            let change = match status {
                "A" => FileChange::Added,
                "D" => FileChange::Removed,
                _ => FileChange::Changed,
            };
            changes.push((path.to_owned(), change));
        }
        Ok(changes)
    }

    /// `base`, with these files as they are in `other`. A file that `other` lacks is absent.
    pub fn compose(&self, base: &Tree, other: &Tree, paths: &[String]) -> Result<Tree, String> {
        if paths.is_empty() {
            return Ok(base.clone());
        }
        let control = GitCommandControl::new();
        let objects = self.objects()?;
        let scratch = tempfile::tempdir_in(&self.directory).map_err(|error| error.to_string())?;
        let index = scratch.path().join("index");
        let git = self.git(&objects, &index, &control);
        git.text(&["read-tree", &base.0], None)?;
        let wanted = paths.iter().map(String::as_str).collect::<std::collections::HashSet<_>>();
        let all = git.text(&["ls-tree", "-r", "-z", &other.0], None)?;
        // First all removals: a folder can have taken the place of a file.
        let mut entries = paths.iter().map(|path| format!("0 {}\t{path}\0", "0".repeat(base.0.len()))).collect::<String>();
        for entry in all.split_terminator('\0') {
            if entry.split_once('\t').is_some_and(|(_, path)| wanted.contains(path)) {
                entries.push_str(entry);
                entries.push('\0');
            }
        }
        git.text(&["update-index", "-z", "--index-info"], Some(entries.as_bytes()))?;
        git.tree()
    }

    /// A file as Git would write it into the checkout, or `None` if the snapshot has none.
    pub fn file(&self, tree: &Tree, path: &str) -> Result<Option<Vec<u8>>, String> {
        let control = GitCommandControl::new();
        let objects = self.objects()?;
        let git = self.git(&objects, &self.live_index, &control);
        let object = format!("{}:{path}", tree.0);
        let exists = git.run(&["cat-file", "-e", &object], None, 0)?;
        if !exists.status.success() {
            // Tell a missing file from a snapshot that is gone.
            git.text(&["cat-file", "-e", &tree.0], None)?;
            return Ok(None);
        }
        let output = git.run(&["cat-file", "--filters", &object], None, FILE_LIMIT)?;
        if !output.status.success() {
            return Err(git_diagnostic(&output.stderr));
        }
        Ok(Some(output.stdout))
    }

    fn objects(&self) -> Result<Objects, String> {
        Objects::current(&self.directory, &self.repository_objects).map_err(|error| error.to_string())
    }

    fn git<'a>(
        &'a self, objects: &'a Objects, index: &'a Path, control: &'a GitCommandControl,
    ) -> SnapshotGit<'a> {
        SnapshotGit {
            directory: &self.root, objects, alternates: &objects.for_reading, index, control, config: &self.config,
        }
    }
}

/// What the index says about the time of each file: `path NUL ctime: seconds:nanoseconds mtime: ...`,
/// and further lines up to the next path. A file copied here keeps its time of writing, but its time of
/// creation is new.
fn recently_written(index: &str) -> Vec<(String, SystemTime)> {
    let oldest = SystemTime::now().checked_sub(WRITTEN_WITHIN).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut written = Vec::new();
    let mut fields = index.split('\0');
    let mut path = fields.next().unwrap_or_default();
    for field in fields {
        let (facts, next) = field.rsplit_once("flags: ")
            .and_then(|(facts, rest)| Some((facts, rest.split_once('\n')?.1))).unwrap_or((field, ""));
        let time = |name: &str| {
            let (seconds, nanoseconds) = facts.split_once(name)?.1.lines().next()?.trim().split_once(':')?;
            let since = Duration::new(seconds.parse().ok()?, nanoseconds.parse().ok()?);
            SystemTime::UNIX_EPOCH.checked_add(since)
        };
        if let Some(at) = time("ctime:").max(time("mtime:")).filter(|at| *at >= oldest) {
            written.push((path.to_owned(), at));
        }
        path = next;
    }
    written
}

/// Git on the files of the checkout, with a private index and a private place for new objects.
struct SnapshotGit<'a> {
    directory: &'a Path,
    objects: &'a Objects,
    alternates: &'a OsStr,
    index: &'a Path,
    control: &'a GitCommandControl,
    config: &'a [(String, &'static str)],
}

impl SnapshotGit<'_> {
    fn run(&self, args: &[&str], input: Option<&[u8]>, limit: usize) -> Result<std::process::Output, String> {
        let mut command = std::process::Command::new(crate::git_executable());
        configure_git_read(&mut command, self.directory, Some(self.index), self.config);
        store::harden(&mut command);
        command
            .env("GIT_OBJECT_DIRECTORY", &self.objects.write_to)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", self.alternates)
            .args(args);
        run_git_output(command, limit, self.control, input).map_err(|error| format!("Git snapshot: {error}"))
    }

    fn text(&self, args: &[&str], input: Option<&[u8]>) -> Result<String, String> {
        let output = self.run(args, input, LIST_LIMIT)?;
        if !output.status.success() {
            return Err(format!("Git snapshot ({}): {}", args[0], git_diagnostic(&output.stderr)));
        }
        String::from_utf8(output.stdout).map_err(|_| "Git snapshot requires UTF-8 paths".into())
    }

    fn tree(&self) -> Result<Tree, String> {
        let tree = self.text(&["write-tree"], None)?;
        Ok(Tree(strip_git_line_ending(&tree).to_owned()))
    }
}

//! Owns one compiled unit on disk: whether it is complete, where it came from and its copy.
//!
//! Cargo keeps a unit in `<profile>/build/<package>/<hash>`. The hash covers the compiler,
//! flags, features, source location and every dependency. Cargo empties the small completion
//! file in `fingerprint` before it works on a unit and fills it when the unit is done.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

const COMPLETION_BYTES: usize = 16;
/// rustc writes these beside their final name and renames them, so another name for the same
/// file never changes. Everything else may be written in place and gets a copy of its own.
const LINKED: [&str; 2] = ["rlib", "rmeta"];
/// Debug information that Cargo leaves out when it decides whether a unit is fresh.
const LEFT_OUT: &str = "pdb";
/// A program this large costs more to copy than it can save: only a build that changes nothing
/// would use it.
const LARGEST_COPY: u64 = 32 * 1024 * 1024;
const FINGERPRINT: &str = "fingerprint";
/// Where Cargo unpacks packages, by version or commit.
const PUBLISHED: [&str; 2] = ["registry/src", "git/checkouts"];

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Moved {
    pub(crate) linked_bytes: u64,
    pub(crate) copied_bytes: u64,
}

pub(crate) struct Unit(pub(crate) PathBuf);

#[derive(PartialEq)]
struct Completion {
    file: PathBuf,
    value: Vec<u8>,
    written: SystemTime,
}

impl Unit {
    /// Whether the unit was compiled from a published package, whose sources never change.
    /// `None` for a unit that compiled nothing itself, such as the run of a build script.
    ///
    /// Cargo names the members of a workspace relative to it. The same member in another
    /// checkout has the same unit name and other sources, and only file times tell them apart.
    /// Who else built into a directory is not known, so no unit of a local package is offered.
    pub(crate) fn is_published(&self, cargo_home: &Path) -> Option<bool> {
        let recorded = std::fs::read_dir(self.0.join("out")).ok()?.flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|extension| extension == "d"))?;
        let text = std::fs::read_to_string(recorded).ok()?;
        let sources = text.lines().next()?.split_once(".d: ")?.1;
        let sources = sources.replace("\\ ", " ");
        Some(PUBLISHED.iter().any(|folder| Path::new(&sources).starts_with(cargo_home.join(folder))))
    }

    fn completion(&self) -> Option<Completion> {
        let file = std::fs::read_dir(self.0.join(FINGERPRINT)).ok()?.flatten()
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|extension| extension == "json"))?
            .with_extension("");
        let value = std::fs::read(&file).ok()?;
        let written = file.metadata().ok()?.modified().ok()?;
        (value.len() == COMPLETION_BYTES).then_some(Completion { file, value, written })
    }

    /// Gives `destination` the same unit. The completion file comes last: without it, whatever
    /// an interruption leaves behind is an unfinished unit that Cargo compiles itself.
    pub(crate) fn copy_to(&self, destination: &Path) -> io::Result<Option<Moved>> {
        let Some(completion) = self.completion() else { return Ok(None) };
        let mut moved = Moved::default();
        let copied = copy_folder(&self.0, destination, &completion.file, &mut moved);
        // A build that started on this unit meanwhile emptied or replaced the file first.
        if copied.is_ok() && self.completion().as_ref() == Some(&completion)
            && let Some(name) = completion.file.file_name()
        {
            copy_file(&completion.file, &destination.join(FINGERPRINT).join(name))?;
            return Ok(Some(moved));
        }
        std::fs::remove_dir_all(destination)?;
        copied.map(|()| None)
    }
}

/// Keeps the time of the last change. Cargo compiles a unit again when one that it depends on
/// looks newer.
fn copy_file(from: &Path, to: &Path) -> io::Result<u64> {
    let bytes = std::fs::copy(from, to)?;
    let changed = from.metadata()?.modified()?;
    std::fs::File::options().write(true).open(to)?.set_modified(changed)?;
    Ok(bytes)
}

fn copy_folder(from: &Path, to: &Path, completion: &Path, moved: &mut Moved) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let path = entry.path();
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_folder(&path, &target, completion, moved)?;
            continue;
        }
        let extension = path.extension().and_then(std::ffi::OsStr::to_str).unwrap_or_default();
        if path == completion || extension == LEFT_OUT {
            continue;
        }
        if LINKED.contains(&extension) {
            std::fs::hard_link(&path, &target)?;
            moved.linked_bytes += entry.metadata()?.len();
        } else if entry.metadata()?.len() > LARGEST_COPY {
            return Err(io::ErrorKind::FileTooLarge.into());
        } else {
            moved.copied_bytes += copy_file(&path, &target)?;
        }
    }
    Ok(())
}

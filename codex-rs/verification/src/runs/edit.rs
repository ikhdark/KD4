//! Owns when a changed file was last edited, what can run it, and where it belongs.

use codex_file_system::file_change_time;
use codex_file_system::open_regular_file_for_read;
use std::fs::File;
use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

use super::names::Words;
use super::names::file_key;
use super::packages::home;

const RUST: &str = "rs";
/// A program has to be built before one of these can run.
pub(super) const COMPILED: &[&str] = &[
    RUST, "c", "cc", "cpp", "cxx", "h", "hh", "hpp", "cs", "fs", "java", "kt", "scala", "swift", "go", "zig", "dart",
];
/// A browser can run these, and a bundler can put them into one file.
pub(super) const WEB: &[&str] =
    &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "vue", "svelte", "astro", "html", "htm"];
/// What servers of any kind run for a request.
pub(super) const SERVED: &[&str] = &[
    "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "vue", "svelte", "astro", "py", "pyw", "php", "rb", "pl", "lua",
    "ex", "exs", "r", "jl",
];
/// Folders whose files a server hands out as they are.
pub(super) const STATIC: &[&str] = &["public", "static", "wwwroot"];
/// Not part of an application by default. A script that explicitly loads one can still run it.
const SEPARATE: &[&str] = &["scripts", "tools", "bin", "docs", "examples"];

/// What the session knows of the last edit that it recorded itself.
#[derive(Clone, Copy, Debug)]
pub struct Recorded {
    pub at: SystemTime,
    /// The file still has the content that this edit left.
    pub is_current: bool,
}

/// A continuous layout-only suffix. Not a run. Bind both ends to the actual source bytes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct Layout {
    pub original_sha256: String,
    pub current_sha256: String,
    pub last_code_edit: Option<SystemTime>,
}

impl Layout {
    /// Follow the exact file versions backwards, independently of delivery order.
    /// An empty suffix anchors a code edit but never exempts it by itself.
    pub fn ending_at(sha: &str, mut segments: Vec<Option<Self>>) -> Option<Self> {
        if segments.len() == 1 {
            let only = segments.pop()??;
            return (only.current_sha256 == sha && only.has_layout()).then_some(only);
        }
        let mut links = std::collections::BTreeMap::new();
        for segment in segments {
            let segment = segment?;
            // Spawn and exact-attempt bindings may refer to the same receipt.
            if let Some(other) = links.insert(segment.current_sha256.clone(), segment.clone())
                && other != segment
            {
                return None;
            }
        }
        let mut end = links.remove(sha)?;
        while !links.is_empty() {
            if end.last_code_edit.is_some() {
                return None;
            }
            let prior = links.remove(&end.original_sha256)?;
            end.original_sha256 = prior.original_sha256;
            end.last_code_edit = prior.last_code_edit;
        }
        end.has_layout().then_some(end)
    }

    fn has_layout(&self) -> bool {
        self.original_sha256 != self.current_sha256 || self.last_code_edit.is_none()
    }
}

/// The last edit of a changed or deleted file.
#[derive(Clone, Debug)]
pub struct Edit {
    pub path: PathBuf,
    pub deleted: bool,
    pub(super) at: SystemTime,
    /// The recorded edit before something else touched the file.
    pub(super) before: Option<SystemTime>,
    /// Exact version before a continuous chain of layout-only edits.
    pub before_layout: Option<String>,
    /// The hash of what the session left in it, if others changed the file after that.
    left: Option<String>,
    /// The hash of what lies there, read once: a decision speaks of one state of the file.
    digest: OnceLock<Option<String>>,
    pub(super) key: String,
    /// The extension, or Rust for a file that a Rust package embeds.
    language: String,
    is_embedded: bool,
    repository: Option<String>,
    app: Option<String>,
    /// The folder of the Cargo package that it belongs to, and the same as a key.
    package: Option<(PathBuf, String)>,
}

impl Edit {
    /// Reads the file, so call it on a blocking thread. Restoring the same content is no edit.
    pub fn of_file(path: PathBuf, recorded: Option<Recorded>) -> Self {
        let at = match recorded {
            Some(Recorded { at, is_current: true }) => at,
            // An unreadable file cannot be shown to be older than any run.
            _ => last_change(&path).unwrap_or_else(SystemTime::now),
        };
        Self { before: recorded.map(|recorded| recorded.at), ..Self::new(path, false, at) }
    }

    /// Embedded source is data for its enclosing program, including comments and spacing.
    pub fn after_layout(mut self, last_code_edit: Option<SystemTime>, original_sha256: String) -> Option<Self> {
        if !self.is_embedded {
            self.at = last_code_edit?;
            self.before = Some(self.at);
            self.before_layout = Some(original_sha256);
        }
        Some(self)
    }

    /// Others changed the file after the session had left it with this content. It answers for that.
    pub fn left_as(self, sha256: Option<String>) -> Self {
        Self { left: sha256, ..self }
    }

    /// Without a known time of the deletion, the folder tells when it last lost or got a file.
    pub fn of_deletion(path: PathBuf, at: Option<SystemTime>) -> Self {
        let folder = path.ancestors().skip(1).find(|folder| folder.is_dir());
        let at = at
            .or_else(|| folder?.metadata().ok()?.modified().ok())
            .unwrap_or_else(SystemTime::now);
        Self::new(path, true, at)
    }

    fn new(path: PathBuf, deleted: bool, at: SystemTime) -> Self {
        let above = |name: &str| {
            path.ancestors().skip(1).find(|folder| folder.join(name).exists()).map(Path::to_path_buf)
        };
        let extension = path.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        let package = above("Cargo.toml");
        let is_embedded = extension != RUST
            && package.as_ref().is_some_and(|package| {
                path.starts_with(package.join("src")) && !package.join("package.json").is_file()
            });
        let repository = above(".git").as_deref().map(file_key);
        let language = if is_embedded { RUST.to_owned() } else { extension };
        let package = package.map(|folder| { let key = file_key(&folder); (folder, key) });
        let app = path.parent().and_then(home).as_deref().map(file_key);
        Self { key: file_key(&path), path, deleted, at, before: None, before_layout: None, left: None, digest: OnceLock::new(), language, is_embedded, repository, app, package }
    }

    /// The same edit in a copy of the file.
    pub(super) fn copied_to(&self, path: &Path) -> Self {
        Self { before: self.before, ..Self::new(path.to_path_buf(), false, self.at) }
    }

    pub(super) fn is_compiled(&self) -> bool {
        COMPILED.contains(&self.language.as_str())
    }

    pub(super) fn is_in(&self, languages: &[&str]) -> bool {
        languages.contains(&self.language.as_str())
    }

    pub(super) fn is_web(&self) -> bool {
        self.is_in(WEB)
    }

    /// Whether a server hands it out unread, so that only a browser runs it.
    pub(super) fn is_static(&self) -> bool {
        let folders = self.key.split('\\');
        self.is_in(&["html", "htm"]) || self.is_web() && folders.into_iter().any(|folder| STATIC.contains(&folder))
    }

    pub(super) fn belongs_to(&self, package: &str) -> bool {
        self.app.as_deref().map_or_else(|| Path::new(&self.key).starts_with(package), |app| app == package)
    }

    /// An app server or bundle runs the application, not unrelated tools in the package.
    pub(super) fn is_app_code(&self, folder: &str) -> bool {
        let base = self.app.as_deref().unwrap_or(folder);
        let Ok(path) = Path::new(&self.key).strip_prefix(base) else { return false };
        let first = path.iter().next().and_then(|name| name.to_str());
        !first.is_some_and(|name| SEPARATE.contains(&name))
    }

    /// Even without package.json a server can be given a folder other than its current one.
    pub(super) fn served_from<'a>(&self, folders: impl IntoIterator<Item = &'a String>) -> bool {
        folders.into_iter().any(|folder| self.is_below([folder]) && self.is_app_code(folder))
    }

    pub(super) fn package_key(&self) -> Option<&String> {
        self.package.as_ref().map(|(_, key)| key)
    }

    /// The folder of its Cargo package.
    pub(super) fn package(&self) -> Option<&Path> {
        self.package.as_ref().map(|(folder, _)| folder.as_path())
    }

    /// Whether one of these folders holds it.
    pub(super) fn is_below<'a>(&self, folders: impl IntoIterator<Item = &'a String>) -> bool {
        folders.into_iter().any(|folder| Path::new(&self.key).starts_with(folder))
    }

    /// Whether the folder lies in the same project. Without a repository it has to be a folder
    /// above the file.
    pub(super) fn is_near(&self, folder: &String) -> bool {
        self.is_below([folder])
            || self.repository.as_ref().is_some_and(|repository| Path::new(folder).starts_with(repository))
    }

    /// Whether it lies below this folder, given as a key, where a compiler can find it by itself. A
    /// package in between would be another program.
    pub(super) fn is_beside(&self, folder: &String) -> bool {
        self.is_below([folder]) && self.package_key().is_none_or(|package| Path::new(folder).starts_with(package))
    }


    /// Whether a script runs an embedded file without the program around it. It has to say which.
    pub(super) fn is_run_directly_by(&self, script: &Words) -> bool {
        self.is_embedded && script.name_file(&self.path)
    }

    pub fn is_script_deletion(&self) -> bool {
        self.deleted && !self.is_compiled()
    }

    /// A recorded revision can name what we left, or the version before layout-only edits.
    pub(super) fn matches(&self, revision: &str) -> bool {
        !self.deleted && (self.before_layout.as_deref() == Some(revision)
            || self.content() == Some(revision))
    }

    /// The hash of the content that the session answers for. None if nothing can be read there.
    pub(super) fn content(&self) -> Option<&str> {
        self.left.as_deref().or_else(|| self.digest.get_or_init(|| super::program::digest(&self.path)).as_deref())
    }

    /// Without what the session left in it, a deleted file has no content to compare.
    pub(super) fn is_gone(&self) -> bool {
        self.deleted && self.left.is_none()
    }
}

pub(super) fn last_change(path: &Path) -> Option<SystemTime> {
    let (file, metadata) = open_regular_file_for_read(path).ok()?;
    changed_at(&file, &metadata)
}

/// A copied file can keep the times of its original, but it was created when it was copied.
pub(super) fn changed_at(file: &File, metadata: &Metadata) -> Option<SystemTime> {
    [metadata.modified().ok(), metadata.created().ok(), file_change_time(file).ok()].into_iter().flatten().max()
}

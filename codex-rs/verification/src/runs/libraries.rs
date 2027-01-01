//! Owns the libraries and object files that a compiler links: by which name Rust code refers to each,
//! which sources it holds, and when it was written.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::build::OUTPUT;
use super::build::values;
use super::crates::library_of;
use super::edit::Edit;
use super::launch::newest;
use super::names::has_ending;
use super::program::Sources;
use crate::workload::build::dependencies;

const LIBRARIES: &[&str] = &["rlib"];
/// They are linked without a name in the code.
const OBJECTS: &[&str] = &["o", "obj", "a", "lib"];
/// Cargo puts a hash of this many digits behind the name of what it keeps for itself.
const HASH_DIGITS: usize = 16;
/// Only what another library needs. The code cannot name these.
const FOR_LIBRARIES: &str = "dependency=";
const MAX_ENTRIES: usize = 500;

/// A library or an object file as it was when the compiler started.
#[derive(Clone)]
pub(super) struct Library {
    /// Its name in the code that is compiled with it. An object file has none.
    pub(super) name: Option<String>,
    /// The name that its own package gave it.
    made_as: String,
    pub(super) path: PathBuf,
    pub(super) written: Option<SystemTime>,
    /// What Cargo lists beside it: its own sources and those of its local dependencies.
    listed: Option<BTreeSet<PathBuf>>,
}

impl Library {
    /// `demo=target/debug/libdemo.rlib` behind `--extern`, or only the file.
    fn given(argument: &str, folder: &Path) -> Option<Self> {
        let (option, file) = argument.rsplit_once('=').unwrap_or(("", argument));
        let path = std::path::absolute(folder.join(file)).ok()?;
        // Options such as `noprelude:` stand in front of the name.
        Self::at(path, option.rsplit([':', '=']).next().filter(|name| is_name(name)))
    }

    fn at(path: PathBuf, alias: Option<&str>) -> Option<Self> {
        let is_library = has_ending(&path, LIBRARIES);
        if !is_library && !has_ending(&path, OBJECTS) {
            return None;
        }
        let stem = path.file_stem()?.to_str()?;
        let own = stem.strip_prefix("lib").unwrap_or(stem);
        let made_as = if has_hash(own) { own.rsplit_once('-').map_or(own, |(name, _)| name) } else { own }.to_owned();
        let list = path.with_extension("d");
        let sources = list.is_file().then(|| dependencies(&list, &path.to_string_lossy(), || false)).flatten();
        Some(Self {
            name: is_library.then(|| alias.unwrap_or(&made_as).to_owned()),
            made_as,
            written: newest([&path]),
            path,
            listed: sources.map(|(sources, _)| sources).filter(|sources| !sources.is_empty()),
        })
    }

    pub(super) fn is_listed(&self) -> bool {
        self.listed.is_some()
    }

    /// Whether it holds the file. None without a list, where only the build that wrote it can tell.
    pub(super) fn holds(
        &self,
        edit: &Edit,
        sources: &mut Sources,
        libraries: &mut BTreeMap<PathBuf, Option<String>>,
    ) -> Option<bool> {
        if let Some(listed) = &self.listed {
            return Some(sources.lists((self.path.clone(), self.written), listed, edit));
        }
        self.name.as_ref()?;
        let package = edit.package()?;
        let name = libraries.entry(package.to_owned()).or_insert_with(|| library_of(package));
        (name.as_ref() == Some(&self.made_as)).then_some(true)
    }
}

/// What the words of a command line give to the compiler.
pub(super) fn libraries(words: &[&str], folder: &Path) -> Vec<Library> {
    let is_input = |at: usize| at == 0 || words[at - 1] != OUTPUT;
    let given = words.iter().enumerate().filter(|(at, _)| is_input(*at));
    let mut found = given.filter_map(|(_, word)| Library::given(word, folder)).collect::<Vec<_>>();
    // It looks in these folders for a library that only the code or `--extern demo` names, and for one
    // of another language behind `-l`.
    let mut others = Vec::new();
    let names = values(words, &["-l"]).into_iter().map(|name| name.rsplit('=').next().unwrap_or(name)).collect::<Vec<_>>();
    for place in values(words, &["-L"]) {
        let folder = folder.join(place.rsplit('=').next().unwrap_or(place));
        others.extend(names.iter().flat_map(|name| [format!("{name}.lib"), format!("lib{name}.a"), format!("lib{name}.lib")]).map(|name| folder.join(name)));
        if !place.starts_with(FOR_LIBRARIES) {
            let entries = folder.read_dir().into_iter().flatten().flatten().map(|entry| entry.path());
            others.extend(entries.filter(|path| has_ending(path, LIBRARIES)).take(MAX_ENTRIES));
        }
    }
    for path in others.into_iter().filter(|path| path.is_file()).filter_map(|path| std::path::absolute(path).ok()) {
        if !found.iter().any(|library| library.path == path) {
            found.extend(Library::at(path, None));
        }
    }
    found
}

fn is_name(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|char| char.is_alphanumeric() || char == '_')
}

/// Whether Cargo made up the name for a file or folder that it keeps for itself.
pub(super) fn has_hash(name: &str) -> bool {
    let hash = name.rsplit('-').next().unwrap_or(name);
    hash.len() == HASH_DIGITS && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

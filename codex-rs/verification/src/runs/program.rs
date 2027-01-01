//! Owns which sources a program file was built from, as far as its build recorded them, and which
//! files it names.

use aho_corasick::AhoCorasick;
use sha2::Digest;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::BufRead;
use std::io::BufReader;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::crates::Unused;
use super::crates::script_of;
use super::crates::unused;
use super::edit::Edit;
use super::launch::newest;
use super::libraries::has_hash;
use super::modules::RUST;
use super::names::Words;
use super::names::file_key;
use super::names::has_ending;
use crate::workload::Installed;
use crate::workload::build::dependencies;
use crate::workload::build::package_contained;
use crate::workload::identity::endpoint;
use crate::workload::installed::receipt_beside;

const PARTS: &[&str] = &["dll", "node", "pyd", "class", "jar"];
const MAX_ENTRIES: usize = 500;

/// The files beside a program can disappear or be replaced before the decision.
pub(super) struct Program {
    pub(super) path: PathBuf,
    pub(super) written: Option<SystemTime>,
    pub(super) parts: Vec<SystemTime>,
    sources: ProgramSources,
}

impl Program {
    pub(super) fn at(path: PathBuf) -> Self {
        let path = std::path::absolute(&path).unwrap_or(path);
        let written = newest([&path]);
        let sources = ProgramSources::read(&path);
        let mut parts: Vec<_> = written.into_iter().collect();
        // Libraries can be loaded at startup. Other executables count only when seen to run.
        if matches!(sources, ProgramSources::Unknown) && written.is_some()
            && let Some(entries) = path.parent().and_then(|folder| folder.read_dir().ok())
        {
            let parts_beside = entries.flatten().take(MAX_ENTRIES).filter_map(|entry| {
                let other = entry.path();
                let extension = other.extension()?;
                let is_part = PARTS.iter().any(|part| extension.eq_ignore_ascii_case(part));
                if !is_part || other == path { return None }
                entry.metadata().ok()?.modified().ok()
            });
            parts.extend(parts_beside);
        }
        Self { path, written, parts, sources }
    }

    fn state(&self) -> State {
        (self.path.clone(), self.written)
    }
}

/// What a started program holds of a changed file.
pub(super) enum Holds {
    Current,
    Older,
    /// The file as it was when a program was written.
    AsWritten(Option<SystemTime>),
    Nothing,
    /// No list of its sources exists.
    Unknown,
}

enum ProgramSources {
    /// Cargo lists every file that it compiled into the program.
    Listed(BTreeSet<PathBuf>),
    /// The publisher recorded the content of every source file.
    Installed(Installed),
    Unknown,
}

impl ProgramSources {
    fn read(program: &Path) -> Self {
        if receipt_beside(program).is_some() {
            let Some(mut installed) = Installed::beside(program, || false) else {
                return Self::Listed(BTreeSet::new());
            };
            let Some(hash) = digest(program) else { return Self::Listed(BTreeSet::new()) };
            installed.keep_binary(&hash);
            return Self::Installed(installed);
        }
        let list = program.with_extension("d");
        if !list.is_file() {
            return Self::Unknown;
        }
        let linked = dependencies(&list, &program.to_string_lossy(), || false).map(|(sources, _)| sources);
        if let Some(sources) = linked.filter(|sources| !sources.is_empty()) {
            return Self::Listed(sources);
        }
        // A list for a different executable proves no dependency, and neither does that of a test
        // program, which Cargo keeps under a name with a hash.
        let is_test = program.file_stem().is_some_and(|name| has_hash(&name.to_string_lossy()));
        if is_test || names_whole_paths(&list) { Self::Listed(BTreeSet::new()) } else { Self::Unknown }
    }
}

/// Whether the list names sources by their whole paths, as Cargo does. A compiler that is called directly
/// names them from a folder that the list does not tell.
fn names_whole_paths(list: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(list) else { return true };
    let sources = text.lines().filter_map(|line| line.split_once(": ")).flat_map(|(_, sources)| sources.split_whitespace());
    sources.into_iter().any(|source| Path::new(source).is_absolute())
}

/// A program or library file in one of its states.
pub(super) type State = (PathBuf, Option<SystemTime>);

/// The names that a program was searched for, and those that it contains.
#[derive(Default)]
struct Named {
    searched: BTreeSet<String>,
    found: BTreeSet<String>,
}

/// What the program files of a session hold. Each is read once for as long as it stays the same.
#[derive(Default)]
pub(super) struct Sources {
    named: BTreeMap<State, Named>,
    /// What a program of Cargo does not use, where that can be told.
    unused: BTreeMap<State, Option<Unused>>,
    /// The keys of the sources that a list names, once one of them was needed.
    listed: BTreeMap<State, BTreeSet<String>>,
    /// The keys of the folders of such sources.
    folders: BTreeMap<PathBuf, String>,
    /// What the build script of each package names. It can change between two decisions.
    scripts: BTreeMap<PathBuf, Option<Words>>,
}

impl Sources {
    /// Forget what only holds for one decision.
    pub(super) fn decide_anew(&mut self) {
        self.scripts.clear();
    }

    /// Whether the build script of a listed package names the file or a folder on the way to it. Cargo
    /// does not see what a script compiles or reads.
    fn is_for_script(&mut self, edit: &Edit, sources: &BTreeSet<PathBuf>) -> bool {
        let Some(package) = edit.package().filter(|_| !has_ending(&edit.path, RUST)) else { return false };
        let Ok(path) = edit.path.strip_prefix(package) else { return false };
        let words = self.scripts.entry(package.to_owned()).or_insert_with(|| {
            let text = std::fs::read_to_string(script_of(package)?).ok()?;
            Some(Words::of(&text))
        });
        words.as_ref().is_some_and(|words| words.name_part(path)) && package_contained(&edit.path, sources)
    }

    pub(super) fn held(&mut self, program: &Program, edit: &Edit) -> Holds {
        match &program.sources {
            ProgramSources::Unknown => Holds::Unknown,
            ProgramSources::Installed(installed) => installed_content(installed, edit),
            ProgramSources::Listed(sources) if self.lists(program.state(), sources, edit) || self.is_for_script(edit, sources) => {
                Holds::AsWritten(program.written)
            }
            ProgramSources::Listed(_) => Holds::Nothing,
        }
    }

    /// Whether the list that Cargo wrote for a file names the edited one. It has the names of the
    /// command that built it: with other letters, or through a link.
    pub(super) fn lists(&mut self, of: State, sources: &BTreeSet<PathBuf>, edit: &Edit) -> bool {
        if edit.deleted {
            return package_contained(&edit.path, sources);
        }
        if sources.contains(&endpoint(&edit.path)) {
            return true;
        }
        let folders = &mut self.folders;
        let keys = self.listed.entry(of).or_insert_with(|| {
            let key = |source: &PathBuf| {
                let (folder, name) = (source.parent()?, source.file_name()?.to_string_lossy().to_lowercase());
                let folder = folders.entry(folder.to_path_buf()).or_insert_with(|| file_key(folder));
                Some(format!("{folder}\\{name}"))
            };
            sources.iter().filter_map(key).collect()
        });
        keys.contains(&edit.key)
    }

    /// Whether nothing in the program uses the file, although Cargo built it as well.
    pub(super) fn leave_out(&mut self, program: &Program, edit: &Edit) -> bool {
        let ProgramSources::Listed(sources) = &program.sources else { return false };
        let unused = self.unused.entry(program.state()).or_insert_with(|| {
            unused(&program.path.file_stem()?.to_string_lossy(), sources, program.written?)
        });
        unused.as_ref().is_some_and(|unused| unused.contains(edit))
    }

    /// Whether the program contains the name, as it must to start or load that file. All names
    /// that this decision can ask for are searched together.
    pub(super) fn names(&mut self, program: &Program, name: &str, all: &BTreeSet<String>) -> bool {
        let named = self.named.entry(program.state()).or_default();
        if !named.searched.contains(name) {
            if program.written.is_none() || newest([&program.path]) != program.written {
                return false;
            }
            let mut wanted = all - &named.searched;
            wanted.insert(name.to_owned());
            named.found.append(&mut contained(&program.path, &wanted));
            named.searched.append(&mut wanted);
        }
        named.found.contains(name)
    }
}

pub(super) fn digest(path: &Path) -> Option<String> {
    let (file, _) = codex_file_system::open_regular_file_for_read(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut hash = sha2::Sha256::new();
    loop {
        let bytes = reader.fill_buf().ok()?;
        let count = bytes.len();
        if count == 0 { break }
        hash.update(bytes);
        reader.consume(count);
    }
    Some(hex::encode(hash.finalize()))
}

fn installed_content(installed: &Installed, edit: &Edit) -> Holds {
    if installed.programs_of(&edit.path).next().is_none() {
        return Holds::Nothing;
    }
    if edit.is_gone() {
        return if installed.lists(&edit.path) { Holds::Older } else { Holds::Current };
    }
    if edit.content().is_some_and(|hash| installed.contains(&edit.path, hash)) {
        Holds::Current
    } else {
        Holds::Older
    }
}

/// Those of the names that stand in the program, as Rust or C store them or as .NET does.
fn contained(program: &Path, names: &BTreeSet<String>) -> BTreeSet<String> {
    let wide = |name: &String| name.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
    let names = names.iter().collect::<Vec<_>>();
    let patterns = names.iter().map(|name| name.as_bytes().to_vec()).chain(names.iter().map(|name| wide(name)));
    let search = AhoCorasick::builder().ascii_case_insensitive(true).build(patterns);
    let (Ok(search), Ok(file)) = (search, std::fs::File::open(program)) else { return BTreeSet::new() };
    let mut found = BTreeSet::new();
    for hit in search.stream_find_iter(BufReader::with_capacity(1024 * 1024, file)).map_while(Result::ok) {
        found.insert(names[hit.pattern().as_usize() % names.len()].clone());
        if found.len() == names.len() {
            break;
        }
    }
    found
}

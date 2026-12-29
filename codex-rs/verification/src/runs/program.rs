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

use super::edit::Edit;
use super::launch::newest;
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

    pub(super) fn holds(&self, edit: &Edit) -> Holds {
        match &self.sources {
            ProgramSources::Unknown => Holds::Unknown,
            ProgramSources::Installed(installed) => installed_content(installed, edit),
            ProgramSources::Listed(sources) => {
                let listed = if edit.deleted {
                    package_contained(&edit.path, sources)
                } else {
                    sources.contains(&endpoint(&edit.path))
                        || through_link(&self.path, &edit.path).is_some_and(|path| sources.contains(&path))
                };
                if listed { Holds::AsWritten(self.written) } else { Holds::Nothing }
            }
        }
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
        // A list for a different executable or an unreadable list proves no dependency.
        let linked = dependencies(&list, &program.to_string_lossy(), || false);
        Self::Listed(linked.map(|(sources, _)| sources).unwrap_or_default())
    }
}

/// The name of the file for a build that reached the project through a link, such as a junction.
fn through_link(program: &Path, file: &Path) -> Option<PathBuf> {
    let (named, real) = (endpoint(program), endpoint(program.canonicalize().ok()?));
    let (named, real) = (named.components().collect::<Vec<_>>(), real.components().collect::<Vec<_>>());
    let is_same = |(a, b): &(&std::path::Component<'_>, &std::path::Component<'_>)| a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
    let common = named.iter().rev().zip(real.iter().rev()).take_while(is_same).count();
    if common == named.len() && common == real.len() {
        return None;
    }
    let (link, target) = (&named[..named.len() - common], &real[..real.len() - common]);
    let file = endpoint(file.canonicalize().ok()?);
    let rest = file.strip_prefix(target.iter().collect::<PathBuf>()).ok()?;
    Some(link.iter().collect::<PathBuf>().join(rest))
}

/// A program file in one of its states.
type State = (PathBuf, Option<SystemTime>);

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
}

impl Sources {
    /// Whether the program contains the name, as it must to start or load that file. All names
    /// that this decision can ask for are searched together.
    pub(super) fn names(&mut self, program: &Program, name: &str, all: &BTreeSet<String>) -> bool {
        let named = self.named.entry((program.path.clone(), program.written)).or_default();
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

fn digest(path: &Path) -> Option<String> {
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
    if edit.deleted {
        return if installed.lists(&edit.path) { Holds::Older } else { Holds::Current };
    }
    if digest(&edit.path).is_some_and(|hash| installed.contains(&edit.path, &hash)) {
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

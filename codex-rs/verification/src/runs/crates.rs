//! Owns which of its listed sources a Rust program does not use. Cargo lists those of every
//! dependency, even when no code refers to it.

use aho_corasick::AhoCorasick;
use codex_file_system::open_regular_file_for_read;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use toml::Value;

use super::edit::Edit;
use super::edit::changed_at;
use super::libraries::has_hash;
use super::modules::Inputs;
use super::modules::RUST;
use super::modules::rust_comments;
use super::names::file_key;
use super::names::has_ending;

const MANIFEST: &str = "Cargo.toml";
const BUILD_SCRIPT: &str = "build.rs";
/// Where a build script leaves the sources that it makes, in a folder with a hash.
const GENERATED: &str = "out";
const LIBRARY: &str = "src/lib.rs";
const PROGRAM: &str = "src/main.rs";
/// Where Cargo finds a program that the manifest does not name.
const PROGRAM_FOLDERS: &[&str] = &["src/bin", "examples"];

/// What Cargo built although nothing in the program refers to it.
#[derive(Default)]
pub(super) struct Unused {
    /// The folders of whole packages, as keys.
    packages: BTreeSet<String>,
    /// The files that only the library of the program's own package holds, as keys.
    files: BTreeSet<String>,
    /// What the program compiles as its own modules. `#[path]` can take a file from any package.
    own: Inputs,
}

impl Unused {
    pub(super) fn contains(&self, edit: &Edit) -> bool {
        (self.files.contains(&edit.key) || edit.package_key().is_some_and(|package| self.packages.contains(package)))
            && !self.own.hold(edit)
    }
}

struct Package {
    folder: PathBuf,
    manifest: Value,
    sources: Vec<PathBuf>,
}

/// Sources that a program uses together or not at all.
struct Part {
    /// The place of its package. Generated and shared files belong to whatever takes them in.
    package: Option<usize>,
    files: Vec<PathBuf>,
}

/// A file as a program was built from it. None if it changed since then: a scratch program is often
/// written anew for the next thing to try, and what it was before is gone.
fn unchanged(file: &Path, built: SystemTime) -> Option<Vec<u8>> {
    let (mut file, metadata) = open_regular_file_for_read(file).ok()?;
    changed_at(&file, &metadata).filter(|at| *at <= built)?;
    let mut text = Vec::new();
    file.read_to_end(&mut text).ok()?;
    Some(text)
}

fn parsed(manifest: Option<Vec<u8>>) -> Option<Value> {
    toml::from_str(&String::from_utf8(manifest?).ok()?).ok()
}

fn manifest(folder: &Path, built: SystemTime) -> Option<Value> {
    parsed(unchanged(&folder.join(MANIFEST), built))
}

fn text<'a>(manifest: &'a Value, table: &str, key: &str) -> Option<&'a str> {
    manifest.get(table)?.get(key)?.as_str()
}

/// The name of the package's library in code.
fn library_name(manifest: &Value) -> Option<String> {
    let name = text(manifest, "lib", "name").or_else(|| text(manifest, "package", "name"))?;
    Some(name.replace('-', "_"))
}

pub(super) fn library_of(package: &Path) -> Option<String> {
    library_name(&parsed(std::fs::read(package.join(MANIFEST)).ok())?)
}

fn script(package: &Path, manifest: &Value) -> Option<PathBuf> {
    let script = package.join(text(manifest, "package", "build").unwrap_or(BUILD_SCRIPT));
    script.is_file().then_some(script)
}

/// The script that Cargo runs before it compiles the package.
pub(super) fn script_of(package: &Path) -> Option<PathBuf> {
    script(package, &parsed(std::fs::read(package.join(MANIFEST)).ok())?)
}

/// The folder of the Cargo package that holds the file.
pub fn package_above(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).find(|folder| folder.join(MANIFEST).is_file())
}

impl Package {
    fn name(&self) -> Option<&str> {
        text(&self.manifest, "package", "name")
    }

    fn listed(&self, path: &str) -> Option<&PathBuf> {
        let path = self.folder.join(path);
        self.sources.iter().find(|source| **source == path)
    }

    /// The first file of its library, if the build used that.
    fn library(&self) -> Option<&PathBuf> {
        self.listed(text(&self.manifest, "lib", "path").unwrap_or(LIBRARY))
    }

    /// The first file of the program that it makes under this name.
    fn program(&self, name: &str) -> Option<&PathBuf> {
        let targets = ["bin", "example"].into_iter().filter_map(|kind| self.manifest.get(kind)?.as_array()).flatten();
        let targets = targets.filter(|target| target.get("name").and_then(Value::as_str) == Some(name));
        let named = targets.filter_map(|target| target.get("path")?.as_str()).map(str::to_owned);
        let own = (self.name() == Some(name)).then(|| PROGRAM.to_owned());
        let found = PROGRAM_FOLDERS.iter().flat_map(|folder| [format!("{folder}/{name}.rs"), format!("{folder}/{name}/main.rs")]);
        named.chain(own).chain(found).find_map(|path| self.listed(&path))
    }

    /// Its sources, and apart from them those that only its library holds, if `program` is another part
    /// of the package. Where that cannot be told of a file, it is among the first.
    fn parts(&self, program: Option<&PathBuf>) -> (Vec<PathBuf>, Option<Vec<PathBuf>>) {
        let mut own = self.sources.clone();
        // Cargo runs it before it compiles the package. The list can lack it.
        let script = script(&self.folder, &self.manifest);
        own.extend(script.clone().filter(|script| !self.sources.contains(script)));
        let (Some(program), Some(library)) = (program, self.library()) else { return (own, None) };
        let others = Inputs::of(script.into_iter().chain([program.clone()]).collect(), &[]);
        if others.is_partial {
            return (own, None);
        }
        let library = Inputs::of(vec![library.clone()], &[]).files;
        let (library, own) = own.into_iter().partition(|file| library.contains(file) && !others.files.contains(file));
        (own, Some(library))
    }

    /// The manifest that it can take the names of its dependencies from.
    fn workspace(&self) -> Option<PathBuf> {
        match text(&self.manifest, "package", "workspace") {
            Some(path) => Some(self.folder.join(path)),
            None => package_above(&self.folder).map(Path::to_path_buf),
        }
    }

    /// Everything by which code can refer to it: the names of its library, its folder in the path of a
    /// file that `#[path]` or `include!` takes, and what its build script tells others.
    fn names(&self, aliases: &[(String, String)]) -> Vec<String> {
        let folder = self.folder.file_name().unwrap_or_default().to_string_lossy();
        let folders = [format!("/{folder}/"), format!("\\{folder}\\")];
        let others = aliases.iter().filter(|(_, name)| self.name() == Some(name)).map(|(alias, _)| alias.clone());
        let links = text(&self.manifest, "package", "links").map(|links| format!("DEP_{}_", links.to_uppercase().replace('-', "_")));
        library_name(&self.manifest).into_iter().chain(others).chain(folders).chain(links).collect()
    }
}

/// Whether a build script made the source. The build folder can lie in a package that has nothing to
/// do with it.
fn is_generated(source: &Path) -> bool {
    source.ancestors().skip(1).filter(|folder| folder.ends_with(GENERATED))
        .any(|folder| folder.parent().and_then(Path::file_name).is_some_and(|name| has_hash(&name.to_string_lossy())))
}

/// The packages of the sources, and the sources that belong to none. None if a manifest changed.
fn packages(sources: &BTreeSet<PathBuf>, built: SystemTime) -> Option<(Vec<Package>, Vec<PathBuf>)> {
    let mut owners = BTreeMap::<&Path, Option<&Path>>::new();
    let mut found = BTreeMap::<&Path, Vec<PathBuf>>::new();
    let mut loose = Vec::new();
    for source in sources {
        let Some(parent) = source.parent() else { continue };
        let owner = *owners.entry(parent).or_insert_with(|| package_above(source));
        match owner.filter(|_| !is_generated(source)) {
            Some(package) => found.entry(package).or_default().push(source.clone()),
            None => loose.push(source.clone()),
        }
    }
    let mut packages = Vec::new();
    for (folder, sources) in found {
        let manifest = manifest(folder, built)?;
        // A workspace without a package of its own makes nothing.
        if manifest.get("package").is_none() {
            loose.extend(sources);
            continue;
        }
        packages.push(Package { folder: folder.to_path_buf(), manifest, sources });
    }
    Some((packages, loose))
}

/// The dependencies that a manifest gives another name than their package has.
fn renamed(manifest: &Value, found: &mut Vec<(String, String)>) {
    for (name, value) in manifest.as_table().into_iter().flatten() {
        if let Some(package) = value.get("package").and_then(Value::as_str) {
            found.push((name.replace('-', "_"), package.to_owned()));
        }
        renamed(value, found);
    }
}

/// The packages that stand in for published ones. Crates that Cargo does not list can use these.
fn patched(manifest: &Value) -> impl Iterator<Item = &str> {
    let sources = manifest.get("patch").and_then(Value::as_table).into_iter().flat_map(|patch| patch.values());
    let entries = sources.filter_map(Value::as_table).flatten();
    entries.map(|(name, entry)| entry.get("package").and_then(Value::as_str).unwrap_or(name))
}

/// Finds names in sources, excluding Rust comments.
struct Search(AhoCorasick);

impl Search {
    fn of(names: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Option<Self> {
        AhoCorasick::new(names).ok().map(Self)
    }

    /// The places of the names that the text of the file holds.
    fn hits<'a>(&'a self, file: &Path, text: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
        let is_rust = has_ending(file, RUST);
        let mut comments = None;
        let hits = self.0.find_overlapping_iter(text).filter(move |hit| {
            if !is_whole(text, hit.start(), hit.end()) {
                return false;
            }
            if !is_rust {
                return true;
            }
            let Some(spans) = comments.get_or_insert_with(|| {
                std::str::from_utf8(text).ok().map(|source| rust_comments(source).peekable())
            }) else {
                // An embedded input with an .rs extension need not be Rust source.
                return !is_line_comment(text, hit.start());
            };
            // Standard overlapping matches arrive in end-offset order. Stream the spans once.
            while spans.next_if(|span| span.end < hit.end()).is_some() {}
            !spans.peek().is_some_and(|span| span.start <= hit.start())
        });
        hits.map(|hit| hit.pattern().as_usize())
    }
}

/// Whether the match is a whole name and not a part of a longer one. A name that ends with `_` is only
/// the start of others.
fn is_whole(text: &[u8], start: usize, end: usize) -> bool {
    let is_part = |at: usize| text.get(at).is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    let cuts = |left: Option<usize>| left.is_some_and(|left| is_part(left) && is_part(left + 1));
    !cuts(start.checked_sub(1)) && (text[..end].ends_with(b"_") || !cuts(end.checked_sub(1)))
}

fn is_line_comment(text: &[u8], at: usize) -> bool {
    let line = text[..at].iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
    text[line..].trim_ascii_start().starts_with(b"//")
}

/// What the program of this name does not use. None if that cannot be told: no package makes such a
/// program, or something changed after it was built.
pub(super) fn unused(program: &str, sources: &BTreeSet<PathBuf>, built: SystemTime) -> Option<Unused> {
    let (packages, loose) = packages(sources, built)?;
    let workspaces = packages.iter().filter_map(Package::workspace).collect::<BTreeSet<_>>();
    let workspaces = workspaces.iter().map(|folder| manifest(folder, built)).collect::<Option<Vec<_>>>()?;
    let manifests = || packages.iter().map(|package| &package.manifest).chain(&workspaces);
    let patched = manifests().flat_map(patched).collect::<BTreeSet<_>>();
    let mut aliases = Vec::new();
    manifests().for_each(|manifest| renamed(manifest, &mut aliases));

    let mut parts = vec![Part { package: None, files: loose }];
    let mut open = vec![0];
    // Each name, and the part that code with this name uses.
    let (mut names, mut named) = (Vec::new(), Vec::new());
    let (mut is_made, mut own) = (false, Inputs::default());
    for (at, package) in packages.iter().enumerate() {
        let start = package.program(program);
        if let Some(start) = start {
            is_made = true;
            own = Inputs::of(vec![start.clone()], &[]);
        }
        let is_patched = package.name().is_some_and(|name| patched.contains(name));
        // Where its library was not built, another package has taken in its files directly.
        if start.is_some() || is_patched || package.library().is_none() {
            open.push(parts.len());
        }
        let (own, library) = package.parts(start);
        parts.push(Part { package: Some(at), files: own });
        parts.extend(library.map(|files| Part { package: Some(at), files }));
        for name in package.names(&aliases) {
            names.push(name);
            named.push(parts.len() - 1);
        }
    }
    if !is_made {
        return None;
    }

    let search = Search::of(&names)?;
    let mut used = open.iter().copied().collect::<BTreeSet<_>>();
    while let Some(at) = open.pop() {
        for file in &parts[at].files {
            if used.len() == parts.len() {
                break;
            }
            let Some(text) = unchanged(file, built) else {
                // A build script can depend on a whole folder.
                if file.is_dir() { continue } else { return None }
            };
            open.extend(search.hits(file, &text).map(|name| named[name]).filter(|part| used.insert(*part)));
        }
    }

    let mut unused = Unused { own, ..Unused::default() };
    for (at, package) in packages.iter().enumerate() {
        let parts_of_it = (0..parts.len()).filter(|part| parts[*part].package == Some(at));
        let (kept, others): (Vec<_>, Vec<_>) = parts_of_it.partition(|part| used.contains(part));
        if kept.is_empty() {
            unused.packages.insert(file_key(&package.folder));
        } else {
            unused.files.extend(others.into_iter().flat_map(|part| &parts[part].files).map(|file| file_key(file)));
        }
    }
    Some(unused)
}

/// Whether one of the files refers to the library in what was built from them. None if none does and
/// one of them changed since then.
pub(super) fn refer_to(files: &BTreeSet<PathBuf>, library: &str, built: SystemTime) -> Option<bool> {
    let search = Search::of([library])?;
    let mut is_complete = true;
    for file in files {
        let Some(text) = unchanged(file, built) else {
            is_complete = false;
            continue;
        };
        if search.hits(file, &text).next().is_some() {
            return Some(true);
        }
    }
    is_complete.then_some(false)
}

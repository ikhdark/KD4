//! Owns the packages of a Cargo workspace: their targets, and the crates that each one can name.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::OnceLock;

use toml::Value;

const MAX_PACKAGES: usize = 2_000;
const MANIFEST: &str = "Cargo.toml";

pub(crate) struct Workspace {
    pub(crate) root: PathBuf,
    pub(crate) packages: Vec<Package>,
    /// The crates that `[workspace.dependencies]` offers, by the name that code uses.
    pub(crate) offered: BTreeSet<String>,
}

pub(crate) struct Package {
    pub(crate) directory: PathBuf,
    /// By the name that code uses. All kinds of dependency count, whichever target names them.
    pub(crate) dependencies: BTreeMap<String, Dependency>,
    pub(crate) targets: Vec<Target>,
    /// The library names of its dependencies, looked up when a name is not declared otherwise.
    libraries: OnceLock<Vec<Option<String>>>,
}

pub(crate) struct Dependency {
    /// The package behind the name.
    pub(crate) package: String,
    /// The directory of a package that is part of the checkout.
    pub(crate) directory: Option<PathBuf>,
    pub(crate) is_renamed: bool,
}

pub(crate) struct Target {
    /// The name that other targets use for a library.
    pub(crate) name: String,
    pub(crate) root: PathBuf,
    pub(crate) is_library: bool,
    /// Its attributes, not its items, say what other crates can name.
    pub(crate) is_macro: bool,
    /// Its code means what the rules of editions since 2018 say.
    pub(crate) is_certain: bool,
    /// Cargo compiles its test code.
    pub(crate) has_tests: bool,
}

impl Workspace {
    /// The workspace that the nearest manifest at or above `directory` belongs to.
    pub(crate) fn around(directory: &Path) -> Option<Self> {
        let nearest = directory.ancestors().find(|folder| folder.join(MANIFEST).is_file())?;
        let holds = |folder: &&Path| read(folder).is_some_and(|document| document.get("workspace").is_some());
        let root = nearest.ancestors().find(holds).unwrap_or(nearest);
        let found = Self::at(root)?;
        // A package can lie inside the folder of a workspace that does not include it.
        if root == nearest || found.packages.iter().any(|package| package.directory == nearest) {
            return Some(found);
        }
        Self::at(nearest)
    }

    fn at(root: &Path) -> Option<Self> {
        let document = read(root)?;
        let shared = document.get("workspace");
        let mut open = Vec::new();
        if document.get("package").is_some() {
            open.push(root.to_path_buf());
        }
        let listed = |key| shared.and_then(|shared| shared.get(key)).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        let excluded = listed("exclude").map(|name| lexical(&root.join(name))).collect::<Vec<_>>();
        for member in listed("members") {
            if member.contains(['*', '?', '[']) {
                let pattern = format!("{}/{member}", glob::Pattern::escape(&root.to_string_lossy()).replace('\\', "/"));
                open.extend(glob::glob(&pattern).ok()?.flatten().filter(|path| path.join(MANIFEST).is_file()).take(MAX_PACKAGES));
            } else {
                open.push(lexical(&root.join(member)));
            }
        }
        open.reverse();
        let offers = shared.and_then(|shared| shared.get("dependencies")).and_then(Value::as_table);
        let mut workspace = Self {
            root: root.to_path_buf(),
            packages: Vec::new(),
            offered: offers.into_iter().flat_map(toml::Table::keys).map(|name| identifier(name)).collect(),
        };
        let mut seen = BTreeSet::new();
        while let Some(directory) = open.pop() {
            if workspace.packages.len() == MAX_PACKAGES {
                return None;
            }
            let is_outside = !directory.starts_with(root) || excluded.iter().any(|folder| directory.starts_with(folder));
            if is_outside || !seen.insert(directory.clone()) {
                continue;
            }
            let Some(package) = read(&directory).and_then(|manifest| Package::read(&manifest, directory, root, shared)) else {
                continue;
            };
            // Cargo also takes in the packages below the root that a member names by path.
            open.extend(package.dependencies.values().filter_map(|dependency| dependency.directory.clone()));
            workspace.packages.push(package);
        }
        Some(workspace)
    }
}

impl Package {
    fn read(manifest: &Value, directory: PathBuf, root: &Path, shared: Option<&Value>) -> Option<Self> {
        let offers = shared.and_then(|shared| shared.get("dependencies")).and_then(Value::as_table);
        let edition = match manifest.get("package")?.get("edition") {
            Some(Value::String(edition)) => Some(&**edition),
            Some(_) => shared.and_then(|shared| shared.get("package")?.get("edition")?.as_str()),
            None => None,
        };
        let is_2015 = edition.is_none_or(|edition| edition == "2015");
        let name = manifest.get("package")?.get("name")?.as_str()?.to_owned();
        let mut dependencies = BTreeMap::new();
        let platforms = manifest.get("target").and_then(Value::as_table);
        for table in std::iter::once(manifest).chain(platforms.into_iter().flat_map(toml::Table::values)) {
            for kind in ["dependencies", "dev-dependencies", "dev_dependencies", "build-dependencies", "build_dependencies"] {
                for (key, value) in table.get(kind).and_then(Value::as_table).into_iter().flatten() {
                    let is_shared = value.get("workspace").and_then(Value::as_bool) == Some(true);
                    let (value, base) = if is_shared { (offers.and_then(|offers| offers.get(key)), root) } else { (Some(value), &*directory) };
                    let given = value.and_then(|value| value.get("package")).and_then(Value::as_str);
                    let path = value.and_then(|value| value.get("path")).and_then(Value::as_str);
                    dependencies.insert(identifier(key), Dependency {
                        package: given.unwrap_or(key).to_owned(),
                        directory: path.map(|path| lexical(&base.join(path))),
                        is_renamed: given.is_some(),
                    });
                }
            }
        }
        let targets = targets(manifest, &name, &directory, is_2015);
        Some(Self { directory, dependencies, targets, libraries: OnceLock::new() })
    }

    pub(crate) fn library(&self) -> Option<&Target> {
        self.targets.iter().find(|target| target.is_library)
    }

    pub(crate) fn manifest(&self) -> PathBuf {
        self.directory.join(MANIFEST)
    }

    /// Whether a dependency from outside the checkout can have a library called `name`, although its
    /// package is called something else. True also when its manifest cannot be found.
    pub(crate) fn may_offer(&self, name: &str) -> bool {
        let libraries = self.libraries.get_or_init(|| {
            self.dependencies.values().filter(|dependency| !dependency.is_renamed).map(|dependency| match &dependency.directory {
                Some(directory) => library_name(directory),
                None => registry_library_name(&dependency.package),
            }).collect()
        });
        libraries.iter().any(|library| library.as_ref().is_none_or(|library| library == name))
    }
}

fn targets(manifest: &Value, name: &str, directory: &Path, is_2015: bool) -> Vec<Target> {
    let mut targets = Vec::new();
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let library = manifest.get("lib");
    let root = library.and_then(|library| text(library, "path")).unwrap_or_else(|| "src/lib.rs".into());
    let given = library.and_then(|library| text(library, "name"));
    // Before 2018, paths start at the root of the crate, and `::` does not mean another crate. A target can differ
    // from its package in this.
    let is_certain = |target: Option<&Value>| !is_2015 && target.and_then(|target| target.get("edition")).is_none();
    let has_tests = |target: Option<&Value>| target.and_then(|target| target.get("test")).and_then(Value::as_bool) != Some(false);
    let is_macro = library.and_then(|library| library.get("proc-macro").or_else(|| library.get("proc_macro"))).and_then(Value::as_bool) == Some(true)
        || library.and_then(|library| library.get("crate-type")).and_then(Value::as_array).is_some_and(|kinds| {
            kinds.iter().any(|kind| kind.as_str() == Some("proc-macro"))
        });
    let name = given.unwrap_or_else(|| identifier(name));
    targets.push(Target { name, root: lexical(&directory.join(root)), is_library: true, is_macro, is_certain: is_certain(library), has_tests: has_tests(library) });
    let package = manifest.get("package");
    let finds = |key: &str| package.and_then(|package| package.get(key)).and_then(Value::as_bool) != Some(false);
    let mut add = |root: PathBuf, target: Option<&Value>, has_tests: bool| targets.push(Target {
        name: String::new(), root: lexical(&root), is_library: false, is_macro: false, is_certain: is_certain(target), has_tests,
    });
    // Cargo compiles the tests inside an example only on request.
    for (kind, folder, switch) in
        [("bin", "src/bin", "autobins"), ("example", "examples", "autoexamples"), ("test", "tests", "autotests"), ("bench", "benches", "autobenches")]
    {
        let has_tests = |target| kind != "example" && has_tests(target);
        for target in manifest.get(kind).and_then(Value::as_array).into_iter().flatten() {
            if let Some(path) = text(target, "path") {
                add(directory.join(path), Some(target), has_tests(Some(target)));
            } else if let Some(name) = text(target, "name") {
                add(directory.join(folder).join(format!("{name}.rs")), Some(target), has_tests(Some(target)));
                add(directory.join(folder).join(&name).join("main.rs"), Some(target), has_tests(Some(target)));
            }
        }
        if finds(switch) {
            for entry in directory.join(folder).read_dir().into_iter().flatten().flatten() {
                // Cargo leaves out what a dot hides.
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let is_file = path.extension().is_some_and(|extension| extension == "rs");
                add(if is_file { path } else { path.join("main.rs") }, None, has_tests(None));
            }
        }
    }
    if finds("autobins") {
        add(directory.join("src/main.rs"), None, true);
    }
    match package.and_then(|package| package.get("build")) {
        Some(Value::String(path)) => add(directory.join(path), None, false),
        Some(Value::Boolean(false)) => {}
        _ => add(directory.join("build.rs"), None, false),
    }
    let mut seen = BTreeSet::new();
    targets.retain(|target| target.root.is_file() && seen.insert(target.root.clone()));
    targets
}

fn read(directory: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(directory.join(MANIFEST)).ok()?;
    toml::from_str::<toml::Table>(&text).ok().map(Value::Table)
}

fn library_name(directory: &Path) -> Option<String> {
    let manifest = read(directory)?;
    let given = manifest.get("lib").and_then(|library| library.get("name")).and_then(Value::as_str);
    Some(identifier(given.or_else(|| manifest.get("package")?.get("name")?.as_str())?))
}

/// The library name of a package that Cargo unpacked from a registry, in any of its versions.
fn registry_library_name(package: &str) -> Option<String> {
    /// The name and folder of every unpacked package. One that Cargo unpacks later is only unknown here.
    static UNPACKED: LazyLock<HashMap<String, PathBuf>> = LazyLock::new(|| {
        let home = std::env::var_os("CARGO_HOME").map(PathBuf::from).or_else(|| Some(std::env::home_dir()?.join(".cargo")));
        let registries = home.and_then(|home| home.join("registry").join("src").read_dir().ok()).into_iter().flatten().flatten();
        let folders = registries.flat_map(|registry| registry.path().read_dir().into_iter().flatten().flatten());
        folders.filter_map(|folder| {
            let name = folder.file_name().into_string().ok()?;
            // `tree-sitter-0.27.1`: the version starts at the first number behind a dash.
            let end = name.match_indices('-').find(|(at, _)| name[at + 1..].starts_with(|char: char| char.is_ascii_digit()))?.0;
            Some((name[..end].to_owned(), folder.path()))
        }).collect()
    });
    library_name(UNPACKED.get(package)?)
}

/// The name that code uses for a package or a dependency.
pub(crate) fn identifier(name: &str) -> String {
    name.replace('-', "_")
}

/// The path without `.` and `..`, by its text alone.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut plain = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                plain.pop();
            }
            other => plain.push(other),
        }
    }
    plain
}

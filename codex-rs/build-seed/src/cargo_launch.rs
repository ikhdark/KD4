//! Owns where a Cargo launch builds: its target directory, profile folders and packages.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::launch::cargo_option_args;
use codex_shell_command::launch::cargo_subcommand_index;
use codex_shell_command::launch::cargo_words;
use codex_shell_command::launch::program_name;
use toml::Table;

use crate::lockfile;
use crate::recipe;

const SELECTING_FLAGS: [&str; 15] = [
    "-p", "--package", "--workspace", "--all", "--exclude", "-F", "--features", "--all-features",
    "--no-default-features", "--lib", "--bin", "--bins", "--tests", "--examples", "--all-targets",
];

/// One Cargo command as it will start.
pub struct CargoLaunch<'a> {
    pub argv: &'a [String],
    pub directory: &'a Path,
    pub environment: &'a HashMap<String, String>,
}

/// What a launch compiles, as far as it can be read without asking Cargo.
#[derive(Debug)]
pub struct CargoBuild {
    pub(crate) target: PathBuf,
    /// The folders of the target directory that receive units, such as `debug`.
    pub(crate) profiles: Vec<PathBuf>,
    /// Equal for builds with the same compiler, flags and profile settings.
    pub(crate) recipe: String,
    /// Equal for builds that select the same packages and features, and so the same units.
    pub(crate) selection: String,
    pub(crate) cargo_home: PathBuf,
    /// The folder of the workspace.
    root: PathBuf,
    manifest: PathBuf,
    package: Table,
    selected: Vec<String>,
}

#[derive(Default)]
struct Options<'a> {
    target_dir: Option<&'a str>,
    manifest: Option<&'a str>,
    profile: Option<&'a str>,
    triples: Vec<&'a str>,
    configs: Vec<&'a str>,
    packages: Vec<&'a str>,
    toolchain: Option<&'a str>,
    /// Every word that changes which units are built.
    selecting: Vec<&'a str>,
}

impl CargoBuild {
    /// `None` when the launch compiles nothing, or when anything about its place is uncertain.
    pub fn of(launch: &CargoLaunch<'_>) -> Option<Self> {
        let (program, args) = launch.argv.split_first()?;
        if program_name(program) != "cargo" || args.iter().any(|arg| is_computed(arg)) {
            return None;
        }
        // `..` must be gone before the folders above are searched for a manifest.
        let directory = std::path::absolute(launch.directory).ok().filter(|folder| folder.is_dir())?;
        let directory = directory.as_path();
        let subcommand = cargo_subcommand_index(args).ok()??;
        let default_profile = match args[subcommand].as_str() {
            "build" | "b" | "check" | "c" | "clippy" | "run" | "r" | "rustc" => "dev",
            "test" | "t" => "test",
            "bench" => "bench",
            _ => return None,
        };
        let options = Options::read(cargo_option_args(args, subcommand))?;
        let variable = |name: &str| {
            launch.environment.iter()
                .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.is_empty())
                .map(|(_, value)| value.as_str())
        };
        // Units would land beside the target directory, in a place of its own.
        if variable("CARGO_BUILD_BUILD_DIR").is_some() {
            return None;
        }
        let place = |path: &str| std::path::absolute(directory.join(path)).ok();
        let manifest = match options.manifest {
            Some(path) => place(path)?,
            None => directory.ancestors().map(|folder| folder.join("Cargo.toml"))
                .find(|path| path.is_file())?,
        };
        let package = read_table(&manifest)?;
        let (root, workspace) = workspace_root(&manifest, &package)?;
        let settings = recipe::Settings::read(directory, &options.configs, &variable)?;
        if settings.build("build-dir").is_some() {
            return None;
        }
        let explicit = options.target_dir
            .or_else(|| variable("CARGO_TARGET_DIR"))
            .or_else(|| variable("CARGO_BUILD_TARGET_DIR"));
        let target = match explicit {
            Some(path) => place(path)?,
            // A configured path is relative to its own file. Such a setting is rare.
            None if settings.build("target-dir").is_some() => return None,
            None => root.join("target"),
        };
        let profile = options.profile.unwrap_or(default_profile);
        let folder = match profile {
            "dev" | "test" => "debug",
            "release" | "bench" => "release",
            custom => custom,
        };
        let mut triples = options.triples;
        if triples.is_empty() {
            triples.extend(variable("CARGO_BUILD_TARGET").or(settings.build("target").and_then(toml::Value::as_str)));
        }
        if !triples.iter().all(|triple| is_triple(triple)) {
            return None;
        }
        let profiles = std::iter::once(PathBuf::from(folder))
            .chain(triples.iter().map(|triple| Path::new(triple).join(folder)))
            .collect();
        let recipe = settings.recipe(
            folder, &triples, options.toolchain, directory, workspace.get("profile"), &variable,
        )?;
        // Checking leaves units of its own kind.
        let kind = if matches!(args[subcommand].as_str(), "check" | "c" | "clippy") { "check" } else { "build" };
        // Another checkout of the same project selects the same.
        let place = manifest.strip_prefix(&root).unwrap_or(&manifest).display();
        let name = package.get("package").and_then(|table| table.get("name")).and_then(toml::Value::as_str);
        let selection = format!("{kind} {place} {} {}", name.unwrap_or_default(), options.selecting.join(" "));
        let cargo_home = match variable("CARGO_HOME") {
            Some(path) => PathBuf::from(path),
            None => Path::new(variable("USERPROFILE")?).join(".cargo"),
        };
        let selected = options.packages.iter().map(|spec| (*spec).to_owned()).collect();
        Some(Self { target, profiles, recipe, selection, cargo_home, root, manifest, package, selected })
    }

    /// The packages that the build can need. This reads the lockfile, which can be large.
    pub(crate) fn packages(&self) -> Option<HashSet<String>> {
        lockfile::needed(&self.root, &self.manifest, &self.package, &self.selected)
    }
}

impl<'a> Options<'a> {
    fn read(args: &'a [String]) -> Option<Self> {
        let mut options = Self::default();
        for (flag, value) in cargo_words(args) {
            if SELECTING_FLAGS.contains(&flag) {
                options.selecting.extend([Some(flag), value].into_iter().flatten());
            }
            match flag {
                "--target-dir" => options.target_dir = Some(value?),
                "--manifest-path" => options.manifest = Some(value?),
                "--profile" => options.profile = Some(value?),
                "--release" => options.profile = Some("release"),
                "--target" => options.triples.push(value?),
                "--config" => options.configs.push(value?),
                "-p" | "--package" => options.packages.push(value?),
                // These move the work or change what a unit contains.
                "-C" | "-Z" | "--lockfile-path" => return None,
                // This build measures its own compilation.
                "--timings" => return None,
                _ if flag.starts_with('+') => options.toolchain = Some(&flag[1..]),
                // A cluster of switches, such as -vr.
                _ if flag.len() > 1 && flag.starts_with('-') && !flag.starts_with("--")
                    && flag[1..].chars().all(|switch| "vqrnl".contains(switch))
                    && flag.contains('r') => options.profile = Some("release"),
                _ => {}
            }
        }
        Some(options)
    }
}

/// Whether a shell would still replace the word, so that it names no folder yet.
fn is_computed(word: &str) -> bool {
    word.contains(['$', '`', '%']) || word.starts_with(['@', '(', '~', '/'])
}

/// Not a file that describes a target, and not a word that Cargo replaces.
fn is_triple(target: &str) -> bool {
    target.matches('-').count() >= 2
        && target.chars().all(|letter| letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_'))
}

pub(crate) fn read_table(path: &Path) -> Option<Table> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

/// The folder of the workspace that owns the manifest, with the manifest that describes it.
pub(crate) fn workspace_root(manifest: &Path, package: &Table) -> Option<(PathBuf, Table)> {
    let folder = manifest.parent()?;
    if package.contains_key("workspace") {
        return Some((folder.to_path_buf(), package.clone()));
    }
    if let Some(named) = package.get("package").and_then(|table| table.get("workspace")) {
        let root = std::path::absolute(folder.join(named.as_str()?)).ok()?;
        let table = read_table(&root.join("Cargo.toml"))?;
        return Some((root, table));
    }
    for ancestor in folder.ancestors().skip(1) {
        let Some(table) = read_table(&ancestor.join("Cargo.toml")) else { continue };
        let Some(workspace) = table.get("workspace") else { continue };
        let excluded = workspace.get("exclude").and_then(toml::Value::as_array).into_iter().flatten()
            .filter_map(toml::Value::as_str)
            .any(|path| folder.starts_with(ancestor.join(path)));
        if !excluded {
            return Some((ancestor.to_path_buf(), table));
        }
    }
    Some((folder.to_path_buf(), package.clone()))
}

//! Owns the identity of a build recipe: compiler, flags, profile settings and Cargo configuration.
//!
//! It selects which earlier builds are worth offering. It is never proof that a unit fits:
//! Cargo decides that from the unit itself.

use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;
use toml::Table;
use toml::Value;

use crate::cargo_launch::read_table;

/// The configuration that changes what a compiled unit contains.
const TABLES: [&str; 4] = ["build", "target", "profile", "env"];
/// Settings of the `build` table that only change how the work is done.
const SCHEDULING: [&str; 3] = ["jobs", "target-dir", "incremental"];
const VARIABLES: [&str; 8] = [
    "RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "CARGO_BUILD_RUSTC", "CARGO_BUILD_RUSTFLAGS",
    "RUSTC_BOOTSTRAP", "RUSTC_WORKSPACE_WRAPPER", "CARGO_HOME",
];
const MAX_INCLUDES: usize = 8;

/// The configuration files and values that apply, in Cargo's order of precedence.
pub(crate) struct Settings(Vec<Table>);

impl Settings {
    pub(crate) fn read<'a>(
        directory: &Path,
        values: &[&str],
        variable: &impl Fn(&str) -> Option<&'a str>,
    ) -> Option<Self> {
        let mut settings = Self(Vec::new());
        for value in values {
            let path = directory.join(value);
            if path.is_file() {
                settings.add(&path, 0)?;
            } else {
                settings.0.push(value.parse().ok()?);
            }
        }
        let home = variable("CARGO_HOME").map(PathBuf::from);
        let folders = directory.ancestors().map(|folder| folder.join(".cargo")).chain(home);
        for folder in folders {
            if let Some(path) = ["config.toml", "config"].iter().map(|name| folder.join(name))
                .find(|path| path.is_file())
            {
                settings.add(&path, 0)?;
            }
        }
        Some(settings)
    }

    fn add(&mut self, path: &Path, depth: usize) -> Option<()> {
        let table = read_table(path)?;
        if depth < MAX_INCLUDES
            && let Some(include) = table.get("include")
        {
            let entries = include.as_array().map_or(std::slice::from_ref(include), Vec::as_slice);
            for entry in entries {
                let named = entry.as_str().or_else(|| entry.get("path")?.as_str())?;
                self.add(&path.parent()?.join(named), depth + 1)?;
            }
        }
        self.0.push(table);
        Some(())
    }

    pub(crate) fn build(&self, name: &str) -> Option<&Value> {
        self.0.iter().find_map(|table| table.get("build")?.get(name))
    }

    /// `None` when the compiler cannot be identified.
    pub(crate) fn recipe<'a>(
        &self,
        folder: &str,
        triples: &[&str],
        toolchain: Option<&str>,
        directory: &Path,
        profiles: Option<&Value>,
        variable: &impl Fn(&str) -> Option<&'a str>,
    ) -> Option<String> {
        let mut parts = vec![folder.to_owned(), triples.join(","), compiler(toolchain, directory, variable)?];
        // Only the settings of profiles matter here, not where they were written.
        parts.extend(profiles.map(Value::to_string));
        for table in &self.0 {
            for name in TABLES {
                let Some(value) = table.get(name) else { continue };
                let mut value = value.clone();
                if let (true, Some(build)) = (name == "build", value.as_table_mut()) {
                    build.retain(|key, _| !SCHEDULING.contains(&key));
                }
                if value.as_table().is_none_or(|table| !table.is_empty()) {
                    parts.push(format!("{name}={value}"));
                }
            }
        }
        parts.extend(VARIABLES.iter().filter_map(|name| Some(format!("{name}={}", variable(name)?))));
        Some(hex::encode(Sha256::digest(parts.join("\n"))))
    }
}

/// Rustup's choice, named by the library that only this exact compiler ships.
fn compiler<'a>(
    toolchain: Option<&str>,
    directory: &Path,
    variable: &impl Fn(&str) -> Option<&'a str>,
) -> Option<String> {
    let home = match variable("RUSTUP_HOME") {
        Some(path) => PathBuf::from(path),
        None => Path::new(variable("USERPROFILE")?).join(".rustup"),
    };
    let settings = read_table(&home.join("settings.toml"))?;
    // A per-folder choice is rare, and its precedence is Rustup's own business.
    if settings.get("overrides").and_then(Value::as_table).is_some_and(|table| !table.is_empty()) {
        return None;
    }
    let chosen = toolchain.or_else(|| variable("RUSTUP_TOOLCHAIN")).map(str::to_owned)
        .or_else(|| directory.ancestors().find_map(toolchain_file))
        .or_else(|| Some(settings.get("default_toolchain")?.as_str()?.to_owned()))?;
    let installed = home.join("toolchains");
    let exact = installed.join(&chosen);
    let folder = if exact.is_dir() {
        exact
    } else {
        let prefix = format!("{chosen}-");
        std::fs::read_dir(installed).ok()?.flatten()
            .find(|entry| {
                // `nightly` must not select `nightly-2025-09-18-…`.
                entry.file_name().to_string_lossy().strip_prefix(&prefix)
                    .is_some_and(|host| host.starts_with(|first: char| first.is_ascii_alphabetic()))
            })?
            .path()
    };
    std::fs::read_dir(folder.join("bin")).ok()?.flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("rustc_driver-") && name.ends_with(".dll"))
}

fn toolchain_file(folder: &Path) -> Option<String> {
    let text = ["rust-toolchain.toml", "rust-toolchain"].iter()
        .find_map(|name| std::fs::read_to_string(folder.join(name)).ok())?;
    match text.parse::<Table>() {
        Ok(table) => Some(table.get("toolchain")?.get("channel")?.as_str()?.to_owned()),
        Err(_) => Some(text.trim().to_owned()),
    }
}

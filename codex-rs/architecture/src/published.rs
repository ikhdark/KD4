//! Owns what a published package says about itself, from the copy that its package manager keeps locally.

use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::Value as Json;
use toml::Table;

use crate::package::Ecosystem;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Published {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// The oldest compiler or runtime that it supports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The name of its library in code, if it says so.
    #[serde(skip)]
    pub(crate) library: Option<String>,
}

/// The unpacked registries of Cargo.
pub(crate) fn cargo_registries() -> Vec<PathBuf> {
    let home = std::env::var_os("CARGO_HOME").filter(|home| !home.is_empty()).map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".cargo")));
    let sources = home.and_then(|home| std::fs::read_dir(home.join("registry/src")).ok());
    sources.into_iter().flatten().flatten().map(|entry| entry.path()).collect()
}

/// None if no local copy of this version is there.
pub(crate) fn read(ecosystem: Ecosystem, name: &str, version: &str, folders: &[PathBuf]) -> Option<Published> {
    match ecosystem {
        Ecosystem::Cargo => {
            let folder = format!("{name}-{version}");
            folders.iter().find_map(|registry| crate_manifest(&registry.join(&folder).join("Cargo.toml")))
        }
        Ecosystem::Npm => folders.iter().find_map(|folder| {
            npm_manifest(&folder.join("node_modules").join(name).join("package.json"), version)
        }),
        Ecosystem::Python => None,
    }
}

pub(crate) fn crate_manifest(path: &Path) -> Option<Published> {
    let document = std::fs::read_to_string(path).ok()?.parse::<Table>().ok()?;
    let text = |table: &str, key: &str| document.get(table)?.get(key)?.as_str().map(str::to_owned);
    Some(Published {
        license: text("package", "license"),
        requires: text("package", "rust-version").map(|version| format!("rust {version}")),
        repository: text("package", "repository"),
        library: text("lib", "name"),
    })
}

fn npm_manifest(path: &Path, version: &str) -> Option<Published> {
    let document = serde_json::from_str::<Json>(&std::fs::read_to_string(path).ok()?).ok()?;
    let text = |value: Option<&Json>| value.and_then(Json::as_str).map(str::to_owned);
    // Only one version lies at the top. The others are nested below what needs them.
    if text(document.get("version")).as_deref() != Some(version) {
        return None;
    }
    let repository = document.get("repository");
    Some(Published {
        license: text(document.get("license")),
        requires: text(document.get("engines").and_then(|engines| engines.get("node"))).map(|version| format!("node {version}")),
        repository: text(repository).or_else(|| text(repository?.get("url"))),
        library: None,
    })
}

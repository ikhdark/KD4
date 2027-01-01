//! Owns reading the packages of a repository from its manifests.

mod cargo;
mod npm;
mod python;

use std::collections::BTreeMap;

use crate::package::Package;
use crate::package::Patch;
use crate::package::split;
use crate::tree::Tree;

pub(crate) const NAMES: &[&str] = &[cargo::NAME, npm::NAME, python::NAME];

/// Files that name packages too, in a form that is not read here.
const UNSUPPORTED: &[&str] = &[
    "yarn.lock", "bun.lock", "bun.lockb", "npm-shrinkwrap.json", "poetry.lock", "pdm.lock", "Pipfile", "Pipfile.lock",
    "requirements.txt", "setup.py", "go.mod", "pom.xml", "build.gradle", "build.gradle.kts", "Gemfile.lock", "composer.lock",
];

#[derive(Default)]
pub(crate) struct Manifests {
    pub(crate) packages: Vec<Package>,
    /// The copies that stand in for published packages. They are technologies and not part of the
    /// repository's own architecture.
    pub(crate) patches: Vec<Patch>,
    /// What each workspace offers its packages: its directory, and the requirement of each name.
    pub(crate) offers: BTreeMap<String, BTreeMap<String, Option<String>>>,
    pub(crate) unread: Vec<String>,
}

pub(crate) fn read(tree: &Tree) -> Manifests {
    let unsupported = tree.paths().iter().filter(|path| UNSUPPORTED.contains(&split(path).1)).cloned();
    let mut found = Manifests { unread: unsupported.collect(), ..Default::default() };
    let named = |name: &str| tree.paths().iter().filter(|path| split(path).1 == name).cloned().collect::<Vec<_>>();
    cargo::read(tree, &named(cargo::NAME), &mut found);
    npm::read(tree, &named(npm::NAME), &mut found);
    python::read(tree, &named(python::NAME), &mut found);
    found
}

/// The first directory at or above this one for which `is_wanted` holds.
fn nearest(directory: &str, is_wanted: impl Fn(&str) -> bool) -> Option<String> {
    let mut directory = directory;
    loop {
        if is_wanted(directory) {
            return Some(directory.to_owned());
        }
        if directory.is_empty() {
            return None;
        }
        directory = split(directory).0;
    }
}

/// What a package without a name is called.
fn folder_name(directory: &str) -> String {
    let name = split(directory).1;
    if name.is_empty() { ".".to_owned() } else { name.to_owned() }
}

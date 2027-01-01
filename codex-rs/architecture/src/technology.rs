//! Owns what is known about one published package: who asks for it, where code uses it, and what
//! would leave with it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::Architecture;
use crate::is_zero;
use crate::package::Dependency;
use crate::package::DependencyKind;
use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::Patch;
use crate::package::split;
use crate::published;
use crate::published::Published;
use crate::shorten;
use crate::usage;

const MAX_REQUIRERS: usize = 20;
const MAX_FILES: usize = 20;
const MAX_LEAVING: usize = 60;

#[derive(Serialize)]
pub struct Technology {
    pub name: String,
    pub ecosystem: Ecosystem,
    pub declared_by: Vec<Declaration>,
    /// The names that were looked for in the sources of those packages.
    pub searched_as: BTreeSet<String>,
    pub used_in: Vec<UsedIn>,
    pub locked: Vec<Version>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patched_by: Option<Patch>,
    /// The published packages that only it brings in: they leave the lock with it.
    pub leaves_with_it: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub leaves_with_it_omitted: usize,
    /// Whether all sources could be read in time.
    pub sources_complete: bool,
}

#[derive(Serialize)]
pub struct Declaration {
    pub package: String,
    pub manifest: String,
    pub kind: DependencyKind,
    pub requirement: Option<String>,
    /// Whether the workspace sets the requirement.
    pub inherited: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

#[derive(Serialize)]
pub struct UsedIn {
    pub package: String,
    pub references: usize,
    pub file_count: usize,
    /// Those with the most references.
    pub files: Vec<FileUse>,
}

#[derive(Serialize)]
pub struct FileUse {
    pub path: String,
    pub references: usize,
}

#[derive(Serialize)]
pub struct Version {
    pub lock: String,
    pub version: String,
    /// What names it as a dependency, in the lock.
    pub required_by: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub required_by_omitted: usize,
    /// How many packages of this repository bring it in, at any distance.
    pub reached_by: usize,
    /// The shortest way to it from one of them.
    pub way: Vec<String>,
    /// What the local copy of its package says; None without one.
    pub published: Option<Published>,
}

impl Architecture {
    /// What the workspace offers for a dependency that does not take it from there. The outer None
    /// says that there is no such offer.
    pub(crate) fn offered(&self, package: &Package, dependency: &Dependency) -> Option<&Option<String>> {
        if dependency.is_inherited || dependency.directory.is_some() {
            return None;
        }
        let offers = self.offers.get(package.workspace.as_deref()?)?;
        offers.iter().find(|(name, _)| package.ecosystem.code_name(name) == dependency.code_name).map(|(_, requirement)| requirement)
    }

    /// How code names the library of a dependency. None if nothing at hand tells.
    pub(crate) fn library(&self, package: &Package, dependency: &Dependency, registries: &[PathBuf]) -> Option<String> {
        if package.ecosystem != Ecosystem::Cargo {
            return (package.ecosystem == Ecosystem::Npm).then(|| dependency.code_name.clone());
        }
        // A manifest that gives the package another name decides what code calls it.
        if dependency.code_name != Ecosystem::Cargo.code_name(&dependency.name) {
            return Some(dependency.code_name.clone());
        }
        if let Some(own) = self.packages.iter().find(|other| {
            other.ecosystem == Ecosystem::Cargo && Some(&other.directory) == dependency.directory.as_ref()
        }) {
            return own.library.clone();
        }
        let patch = self.patches.iter().find(|patch| patch.name == dependency.name).and_then(|patch| patch.directory.as_ref());
        let published = match patch {
            Some(directory) => published::crate_manifest(&self.tree.root().join(directory).join("Cargo.toml")),
            None => self.lock_of(Ecosystem::Cargo, package.workspace.as_deref().unwrap_or(&package.directory)).and_then(|lock| {
                lock.named(&dependency.name).find_map(|at| {
                    published::read(Ecosystem::Cargo, &dependency.name, &lock.packages[at].version, registries)
                })
            }),
        };
        Some(published?.library.unwrap_or_else(|| dependency.code_name.clone()))
    }

    /// The dependencies with this name in each ecosystem that knows it. None if nothing does.
    pub fn technology(&self, name: &str, deadline: Instant) -> Vec<Technology> {
        let ecosystems = [Ecosystem::Cargo, Ecosystem::Npm, Ecosystem::Python];
        ecosystems.into_iter().filter_map(|ecosystem| self.technology_in(ecosystem, name, deadline)).collect()
    }

    fn technology_in(&self, ecosystem: Ecosystem, name: &str, deadline: Instant) -> Option<Technology> {
        let key = ecosystem.key(name);
        let declaring = self.packages.iter().enumerate().filter(|(_, package)| package.ecosystem == ecosystem)
            .flat_map(|(at, package)| package.dependencies.iter().map(move |dependency| (at, dependency)))
            .filter(|(_, dependency)| ecosystem.key(&dependency.name) == key).collect::<Vec<_>>();
        let registries = published::cargo_registries();
        let patched_by = self.patches.iter().find(|patch| ecosystem == Ecosystem::Cargo && ecosystem.key(&patch.name) == key).cloned();
        let patched_folder = patched_by.as_ref().and_then(|patch| Some(self.tree.root().join(patch.directory.as_ref()?)));
        let mut locked = Vec::new();
        let mut leaving = BTreeSet::new();
        for lock in self.locks.iter().filter(|lock| lock.ecosystem == ecosystem) {
            let entries = lock.named(name).collect::<BTreeSet<_>>();
            if entries.is_empty() {
                continue;
            }
            let dependents = lock.dependents();
            let label = |at: usize| {
                let entry = &lock.packages[at];
                if entry.own.is_some() { entry.name.clone() } else { format!("{} {}", entry.name, entry.version) }
            };
            // npm keeps the published copy beside the lock.
            let folders = if ecosystem == Ecosystem::Npm { vec![self.npm_folder(&lock.path)] } else { registries.clone() };
            for at in &entries {
                let (way, owners) = lock.origins(*at, &dependents);
                let mut required_by = dependents[*at].iter().map(|at| label(*at)).collect::<Vec<_>>();
                required_by.sort_unstable();
                let required_by_omitted = shorten(&mut required_by, MAX_REQUIRERS);
                let entry = &lock.packages[*at];
                locked.push(Version {
                    lock: lock.path.clone(),
                    version: entry.version.clone(),
                    required_by,
                    required_by_omitted,
                    reached_by: owners.len(),
                    way: way.into_iter().map(label).collect(),
                    published: match &patched_folder {
                        Some(folder) => published::crate_manifest(&folder.join("Cargo.toml")),
                        None => published::read(ecosystem, &entry.name, &entry.version, &folders),
                    },
                });
            }
            let (with, without) = (lock.reached_without(&BTreeSet::new()), lock.reached_without(&entries));
            leaving.extend(with.difference(&without).filter(|at| !entries.contains(at)).map(|at| label(*at)));
        }
        if declaring.is_empty() && locked.is_empty() {
            return None;
        }

        let mut wanted = BTreeMap::<usize, BTreeSet<String>>::new();
        for (at, dependency) in &declaring {
            let library = self.library(&self.packages[*at], dependency, &registries);
            wanted.entry(*at).or_default().insert(library.unwrap_or_else(|| dependency.code_name.clone()));
        }
        let (usages, sources_complete) = usage::scan(&self.tree, &self.packages, &self.patches, &wanted, deadline);
        let mut used_in = Vec::new();
        for (at, usage) in &usages {
            let files = usage.references.values().flatten();
            let mut files = files.map(|(path, references)| FileUse { path: path.clone(), references: *references }).collect::<Vec<_>>();
            if files.is_empty() {
                continue;
            }
            files.sort_by(|left, right| right.references.cmp(&left.references).then_with(|| left.path.cmp(&right.path)));
            let (references, file_count) = (files.iter().map(|file| file.references).sum(), files.len());
            files.truncate(MAX_FILES);
            used_in.push(UsedIn { package: self.name(*at), references, file_count, files });
        }
        used_in.sort_by(|left, right| right.references.cmp(&left.references).then_with(|| left.package.cmp(&right.package)));
        let mut leaves_with_it = leaving.into_iter().collect::<Vec<_>>();
        let leaves_with_it_omitted = shorten(&mut leaves_with_it, MAX_LEAVING);
        Some(Technology {
            name: name.to_owned(),
            ecosystem,
            declared_by: declaring.into_iter().map(|(at, dependency)| Declaration {
                package: self.name(at),
                manifest: self.packages[at].manifest.clone(),
                kind: dependency.kind,
                requirement: dependency.requirement.clone(),
                inherited: dependency.is_inherited,
                optional: dependency.is_optional,
                features: dependency.features.clone(),
            }).collect(),
            searched_as: wanted.into_values().flatten().collect(),
            used_in,
            locked,
            patched_by,
            leaves_with_it,
            leaves_with_it_omitted,
            sources_complete,
        })
    }

    fn npm_folder(&self, lock: &str) -> PathBuf {
        self.tree.root().join(split(lock).0)
    }
}

//! Owns the overview of a whole repository: its packages by layer, and what is duplicated or unused.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::Architecture;
use crate::is_zero;
use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::Patch;
use crate::package::is_within;
use crate::published;
use crate::shorten;
use crate::usage;
use crate::usage::Usage;

const MAX_SPLITS: usize = 100;
const MAX_REQUIRERS: usize = 6;

#[derive(Serialize)]
pub struct Survey {
    pub repository_root: PathBuf,
    /// Lowest layer first.
    pub packages: Vec<PackageRow>,
    /// Packages that build on each other, each as one shortest circle.
    pub cycles: Vec<Vec<String>>,
    pub locks: Vec<LockRow>,
    /// Packages that ask for a version themselves although their workspace offers one.
    pub own_requirements: Vec<OwnRequirement>,
    pub patches: Vec<Patch>,
    /// Manifests and locks that could not be read.
    pub unread: Vec<String>,
    /// Whether all sources could be read in time. Without it, counts and unnamed dependencies are missing.
    pub sources_complete: bool,
}

#[derive(Serialize)]
pub struct PackageRow {
    pub name: String,
    pub path: String,
    pub ecosystem: Ecosystem,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub library: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<String>,
    /// The longest chain of packages below it.
    pub depth: usize,
    pub builds_on: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tests_with: Vec<String>,
    pub used_by: usize,
    /// How many packages are below and above it at any distance.
    pub reaches: usize,
    pub reached_by: usize,
    /// How many published packages it declares.
    pub technologies: usize,
    pub files: usize,
    pub lines: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unnamed_dependencies: Vec<String>,
}

#[derive(Serialize)]
pub struct LockRow {
    pub path: String,
    pub packages: usize,
    pub several_versions: Vec<Split>,
    #[serde(skip_serializing_if = "is_zero")]
    pub several_versions_omitted: usize,
}

#[derive(Serialize)]
pub struct Split {
    pub name: String,
    pub versions: Vec<SplitVersion>,
}

#[derive(Serialize)]
pub struct SplitVersion {
    pub version: String,
    pub required_by: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub required_by_omitted: usize,
}

#[derive(Serialize)]
pub struct OwnRequirement {
    pub package: String,
    pub dependency: String,
    pub requirement: Option<String>,
    pub offered: Option<String>,
}

impl Architecture {
    /// `within` limits the packages to those in a directory. Everything else covers the repository.
    pub fn survey(&self, within: Option<&str>, deadline: Instant) -> Survey {
        let within = crate::package::join("", within.unwrap_or_default());
        let mut wanted = (0..self.packages.len()).filter(|at| is_within(&self.packages[*at].directory, &within)).collect::<Vec<_>>();
        let registries = published::cargo_registries();
        // The same crate is declared by many packages.
        let mut libraries = BTreeMap::<String, Option<String>>::new();
        let mut names = BTreeMap::new();
        for at in &wanted {
            let package = &self.packages[*at];
            let crates = package.dependencies.iter().filter(|_| package.ecosystem == Ecosystem::Cargo);
            let named = crates.flat_map(|dependency| {
                let library = libraries.entry(dependency.code_name.clone()).or_insert_with(|| self.library(package, dependency, &registries));
                library.clone().into_iter().chain([dependency.code_name.clone()])
            });
            names.insert(*at, named.collect::<BTreeSet<_>>());
        }
        let (usages, is_complete) = usage::scan(&self.tree, &self.packages, &self.patches, &names, deadline);
        wanted.sort_by_key(|at| (self.graph.depth(*at), &self.packages[*at].name));
        let packages = wanted.iter().map(|at| {
            let (package, none) = (&self.packages[*at], Usage::default());
            let usage = usages.get(at).unwrap_or(&none);
            PackageRow {
                name: package.name.clone(),
                path: package.directory.clone(),
                ecosystem: package.ecosystem,
                version: package.version.clone(),
                library: package.library.is_some(),
                programs: package.programs.clone(),
                depth: self.graph.depth(*at),
                builds_on: self.names(self.graph.edges(*at).keys().copied()),
                tests_with: self.names(self.graph.development(*at).iter().copied()),
                used_by: self.graph.dependents(*at).len(),
                reaches: self.graph.below(*at).len(),
                reached_by: self.graph.above(*at).len(),
                technologies: package.dependencies.iter().filter(|dependency| !self.is_own(package, dependency))
                    .map(|dependency| &dependency.name).collect::<BTreeSet<_>>().len(),
                files: usage.files,
                lines: usage.lines,
                unnamed_dependencies: if is_complete { unnamed(package, usage, &libraries) } else { Vec::new() },
            }
        });
        Survey {
            packages: packages.collect(),
            repository_root: self.tree.root().to_path_buf(),
            cycles: self.graph.cycles().into_iter().map(|way| way.into_iter().map(|at| self.name(at)).collect()).collect(),
            locks: self.lock_rows(),
            own_requirements: self.own_requirements(),
            patches: self.patches.clone(),
            unread: self.unread.clone(),
            sources_complete: is_complete,
        }
    }

    fn lock_rows(&self) -> Vec<LockRow> {
        let rows = self.locks.iter().map(|lock| {
            let dependents = lock.dependents();
            let splits = lock.split_versions().into_iter().map(|(name, versions)| Split {
                name: name.to_owned(),
                versions: versions.into_iter().map(|(version, places)| {
                    let mut required_by = places.iter().flat_map(|at| &dependents[*at]).map(|at| {
                        let by = &lock.packages[*at];
                        if by.own.is_some() { by.name.clone() } else { format!("{} {}", by.name, by.version) }
                    }).collect::<Vec<_>>();
                    required_by.sort_unstable();
                    required_by.dedup();
                    let required_by_omitted = shorten(&mut required_by, MAX_REQUIRERS);
                    SplitVersion { version: version.to_owned(), required_by, required_by_omitted }
                }).collect(),
            });
            let mut several_versions = splits.collect::<Vec<_>>();
            let several_versions_omitted = shorten(&mut several_versions, MAX_SPLITS);
            LockRow { path: lock.path.clone(), packages: lock.packages.len(), several_versions, several_versions_omitted }
        });
        rows.collect()
    }

    fn own_requirements(&self) -> Vec<OwnRequirement> {
        let rows = self.packages.iter().flat_map(|package| {
            package.dependencies.iter().filter_map(move |dependency| {
                let offered = self.offered(package, dependency)?;
                Some(OwnRequirement {
                    package: package.name.clone(),
                    dependency: dependency.name.clone(),
                    requirement: dependency.requirement.clone(),
                    offered: offered.clone(),
                })
            })
        });
        rows.collect()
    }
}

/// The dependencies that no source of the package names. Only crates are judged: elsewhere a package
/// is often used through a program or a configuration. One whose library name is unknown is left out.
fn unnamed(package: &Package, usage: &Usage, libraries: &BTreeMap<String, Option<String>>) -> Vec<String> {
    if package.ecosystem != Ecosystem::Cargo || usage.files == 0 {
        return Vec::new();
    }
    let silent = package.dependencies.iter().filter(|dependency| {
        let library = libraries.get(&dependency.code_name).and_then(Option::as_ref);
        library.is_some_and(|library| !usage.mentions(library) && !usage.mentions(&dependency.code_name))
    });
    silent.map(|dependency| dependency.name.clone()).collect::<BTreeSet<_>>().into_iter().collect()
}

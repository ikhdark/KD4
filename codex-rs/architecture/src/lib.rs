//! Owns the architecture of a repository: its packages, how they build on each other, and the
//! published technologies under them, read from manifests, locks and the text of sources.
//!
//! It knows packages and not symbols. Nothing here runs a package manager or uses the network.

mod comparison;
mod graph;
mod impact;
mod lock;
mod manifest;
mod package;
mod published;
mod survey;
mod technology;
mod tree;
mod usage;

use std::collections::BTreeMap;

pub use comparison::Comparison;
pub use comparison::Finding;
pub use comparison::FindingKind;
pub use impact::Impact;
pub use package::DependencyKind;
pub use package::Ecosystem;
pub use survey::Survey;
pub use technology::Technology;
pub use tree::Tree;
pub use tree::is_manifest;

use graph::Graph;
use lock::Lock;
use package::Dependency;
use package::Package;
use package::Patch;
use package::is_within;
use package::split;

pub struct Architecture {
    tree: Tree,
    packages: Vec<Package>,
    patches: Vec<Patch>,
    offers: BTreeMap<String, BTreeMap<String, Option<String>>>,
    graph: Graph,
    locks: Vec<Lock>,
    unread: Vec<String>,
}

impl Architecture {
    /// Blocks on files.
    pub fn read(tree: Tree) -> Self {
        let manifest::Manifests { packages, patches, offers, mut unread } = manifest::read(&tree);
        let locks = lock::read(&tree, &packages, &mut unread);
        Self { graph: Graph::of(&packages), tree, packages, patches, offers, locks, unread }
    }

    fn name(&self, at: usize) -> String {
        self.packages[at].name.clone()
    }

    fn names(&self, places: impl IntoIterator<Item = usize>) -> Vec<String> {
        let mut names = places.into_iter().map(|at| self.name(at)).collect::<Vec<_>>();
        names.sort_unstable();
        names
    }

    /// Whether the dependency is another package of this repository.
    fn is_own(&self, package: &Package, dependency: &Dependency) -> bool {
        self.packages.iter().any(|other| {
            other.ecosystem == package.ecosystem && match &dependency.directory {
                Some(directory) => other.directory == *directory,
                None => package.ecosystem != Ecosystem::Cargo
                    && package.ecosystem.key(&other.name) == package.ecosystem.key(&dependency.name),
            }
        // pnpm and Yarn install nothing else for this kind of requirement.
        }) || dependency.requirement.as_deref().is_some_and(|requirement| requirement.starts_with("workspace:"))
    }

    /// The lock that pins the dependencies of a package in this directory.
    fn lock_of(&self, ecosystem: Ecosystem, directory: &str) -> Option<&Lock> {
        let locks = self.locks.iter().filter(|lock| lock.ecosystem == ecosystem);
        locks.filter(|lock| is_within(directory, split(&lock.path).0)).max_by_key(|lock| split(&lock.path).0.len())
    }

    /// Manifests and locks that could not be read, or are in a form that is not supported.
    pub fn unread(&self) -> &[String] {
        &self.unread
    }

    /// Each published dependency that a package declares.
    fn technologies(&self) -> impl Iterator<Item = (&Package, &Dependency)> {
        self.packages.iter().flat_map(|package| package.dependencies.iter().map(move |dependency| (package, dependency)))
            .filter(|(package, dependency)| !self.is_own(package, dependency))
    }
}

/// A list that says how much of it was left out.
fn shorten<T>(list: &mut Vec<T>, most: usize) -> usize {
    let omitted = list.len().saturating_sub(most);
    list.truncate(most);
    omitted
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

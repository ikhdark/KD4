//! Owns the exact packages that a lockfile pins, and which of them bring in which.

mod cargo;
mod npm;
mod pnpm;
mod uv;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::is_within;
use crate::package::split;
use crate::tree::Tree;

pub(crate) const NAMES: &[&str] = &[cargo::NAME, npm::NAME, pnpm::NAME, uv::NAME];

pub(crate) struct Locked {
    pub(crate) name: String,
    pub(crate) version: String,
    /// The package of this repository, by its place in the architecture.
    pub(crate) own: Option<usize>,
    /// Places in the same lock.
    pub(crate) dependencies: Vec<usize>,
}

pub(crate) struct Lock {
    pub(crate) path: String,
    pub(crate) ecosystem: Ecosystem,
    pub(crate) packages: Vec<Locked>,
}

/// The locks that pin packages of this repository. Another one belongs to a vendored copy.
pub(crate) fn read(tree: &Tree, packages: &[Package], unread: &mut Vec<String>) -> Vec<Lock> {
    let mut locks = Vec::new();
    for path in tree.paths() {
        let (directory, name) = split(path);
        let (ecosystem, parse): (_, fn(&str, &Owners<'_>) -> Option<Vec<Locked>>) = match name {
            cargo::NAME => (Ecosystem::Cargo, cargo::read),
            npm::NAME => (Ecosystem::Npm, npm::read),
            pnpm::NAME => (Ecosystem::Npm, pnpm::read),
            uv::NAME => (Ecosystem::Python, uv::read),
            _ => continue,
        };
        let owners = Owners { packages, ecosystem, directory };
        if !packages.iter().any(|package| package.ecosystem == ecosystem && is_within(&package.directory, directory)) {
            continue;
        }
        match tree.text(path).and_then(|text| parse(&text, &owners)) {
            Some(packages) => locks.push(Lock { path: path.clone(), ecosystem, packages }),
            None => unread.push(path.clone()),
        }
    }
    locks
}

/// Which locked entries are packages of this repository.
struct Owners<'a> {
    packages: &'a [Package],
    ecosystem: Ecosystem,
    /// Where the lock lies.
    directory: &'a str,
}

impl Owners<'_> {
    fn named(&self, name: &str) -> Option<usize> {
        let key = self.ecosystem.key(name);
        self.packages.iter().position(|package| {
            package.ecosystem == self.ecosystem && self.ecosystem.key(&package.name) == key
                && is_within(&package.directory, self.directory)
        })
    }

    /// The package at a path that the lock gives.
    fn at(&self, path: &str) -> Option<usize> {
        let directory = crate::package::join(self.directory, path);
        self.packages.iter().position(|package| package.ecosystem == self.ecosystem && package.directory == directory)
    }
}

impl Lock {
    pub(crate) fn named<'a>(&'a self, name: &str) -> impl Iterator<Item = usize> + 'a {
        let key = self.ecosystem.key(name);
        let is_named = move |locked: &Locked| locked.own.is_none() && self.ecosystem.key(&locked.name) == key;
        self.packages.iter().enumerate().filter(move |(_, locked)| is_named(locked)).map(|(at, _)| at)
    }

    /// Which entries name each entry as a dependency.
    pub(crate) fn dependents(&self) -> Vec<Vec<usize>> {
        let mut dependents = vec![Vec::new(); self.packages.len()];
        for (at, locked) in self.packages.iter().enumerate() {
            for dependency in &locked.dependencies {
                dependents[*dependency].push(at);
            }
        }
        dependents
    }

    /// Everything that the packages of this repository still bring in when these entries are gone.
    pub(crate) fn reached_without(&self, gone: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut open = (0..self.packages.len()).filter(|at| self.packages[*at].own.is_some()).collect::<Vec<_>>();
        let mut reached = open.iter().copied().collect::<BTreeSet<_>>();
        while let Some(at) = open.pop() {
            for next in self.packages[at].dependencies.iter().filter(|next| !gone.contains(next)) {
                if reached.insert(*next) {
                    open.push(*next);
                }
            }
        }
        reached
    }

    /// The shortest way from a package of this repository to the entry, from the entry upwards, and
    /// every package of this repository that reaches it.
    pub(crate) fn origins(&self, entry: usize, dependents: &[Vec<usize>]) -> (Vec<usize>, BTreeSet<usize>) {
        let mut before = BTreeMap::from([(entry, entry)]);
        let (mut open, mut first, mut owners) = (VecDeque::from([entry]), None, BTreeSet::new());
        while let Some(at) = open.pop_front() {
            if let Some(own) = self.packages[at].own {
                first = first.or(Some(at));
                owners.insert(own);
            }
            for next in &dependents[at] {
                before.entry(*next).or_insert_with(|| { open.push_back(*next); at });
            }
        }
        let mut chain = Vec::new();
        let mut at = first;
        while let Some(place) = at {
            chain.push(place);
            at = before.get(&place).copied().filter(|next| *next != place);
        }
        (chain, owners)
    }

    /// The names that it pins in several versions, with the entries of each version. A lock can have
    /// several entries of one version, such as one for each platform.
    pub(crate) fn split_versions(&self) -> BTreeMap<&str, BTreeMap<&str, Vec<usize>>> {
        let mut names = BTreeMap::<&str, BTreeMap<&str, Vec<usize>>>::new();
        for (at, locked) in self.packages.iter().enumerate().filter(|(_, locked)| locked.own.is_none()) {
            names.entry(&locked.name).or_default().entry(&locked.version).or_default().push(at);
        }
        names.retain(|_, versions| versions.len() > 1);
        names
    }
}

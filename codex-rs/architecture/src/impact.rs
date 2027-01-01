//! Owns which packages and programs take in a change to a file.

use std::collections::BTreeSet;

use codex_git_utils::Coupling;
use serde::Serialize;

use crate::Architecture;
use crate::is_zero;
use crate::package::Ecosystem;
use crate::package::is_within;
use crate::shorten;
use crate::usage::is_source;

const MAX_NAMES: usize = 40;

#[derive(Serialize)]
pub struct Impact {
    pub path: String,
    pub package: Option<String>,
    /// The packages that name it as a dependency.
    pub used_by: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub used_by_omitted: usize,
    /// The packages that use it only for their tests, examples and tools.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tested_by: Vec<String>,
    /// How many packages build on it at any distance, of how many in its ecosystem.
    pub reached_by: usize,
    pub packages: usize,
    /// The programs that are built from it.
    pub programs: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub programs_omitted: usize,
    /// The files that were usually committed with it. None if the history could not be read.
    pub changes_with: Option<Coupling>,
}

impl Architecture {
    /// Without the history, which the caller adds.
    pub fn impact(&self, path: &str) -> Impact {
        let path = crate::package::join("", path);
        // The innermost package holds the file.
        let owner = (0..self.packages.len()).filter(|at| is_within(&path, &self.packages[*at].directory))
            // A folder can hold a package of several ecosystems. The file tells which one it is for.
            .max_by_key(|at| (self.packages[*at].directory.len(), is_source(self.packages[*at].ecosystem, &path)));
        let patch = self.patches.iter().filter(|patch| patch.directory.as_ref().is_some_and(|folder| is_within(&path, folder)))
            .max_by_key(|patch| patch.directory.as_ref().map(String::len));
        let is_patch = patch.and_then(|patch| patch.directory.as_ref()).is_some_and(|folder| {
            owner.is_none_or(|at| self.packages[at].directory.len() < folder.len())
        });
        let (name, ecosystem, direct, reached) = match (patch.filter(|_| is_patch), owner) {
            // A copy of a published package can be reached through other published ones.
            (Some(patch), _) => {
                let (mut direct, mut reached) = (BTreeSet::new(), BTreeSet::new());
                for lock in self.locks.iter().filter(|lock| lock.ecosystem == Ecosystem::Cargo) {
                    let dependents = lock.dependents();
                    for entry in lock.named(&patch.name) {
                        direct.extend(dependents[entry].iter().filter_map(|by| lock.packages[*by].own));
                        reached.extend(lock.origins(entry, &dependents).1);
                    }
                }
                (Some(patch.name.clone()), Ecosystem::Cargo, direct, reached)
            }
            (None, Some(at)) => {
                let direct = self.graph.dependents(at).iter().copied().collect();
                (Some(self.name(at)), self.packages[at].ecosystem, direct, self.graph.above(at).into_keys().collect())
            }
            (None, None) => (None, Ecosystem::Cargo, BTreeSet::new(), BTreeSet::new()),
        };
        let holders = reached.iter().copied().chain(owner.filter(|_| !is_patch));
        let mut programs = holders.flat_map(|at| self.packages[at].programs.clone()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        let mut used_by = self.names(direct);
        Impact {
            path,
            package: name,
            used_by_omitted: shorten(&mut used_by, MAX_NAMES),
            used_by,
            tested_by: owner.filter(|_| !is_patch).map(|at| self.names(self.graph.tested_by(at))).unwrap_or_default(),
            reached_by: reached.len(),
            packages: self.packages.iter().filter(|package| package.ecosystem == ecosystem).count(),
            programs_omitted: shorten(&mut programs, MAX_NAMES),
            programs,
            changes_with: None,
        }
    }
}

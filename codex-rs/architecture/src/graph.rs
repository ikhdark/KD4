//! Owns how the packages of a repository build on each other.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use crate::package::DependencyKind;
use crate::package::Ecosystem;
use crate::package::Package;

pub(crate) struct Graph {
    /// What each package builds on. Development dependencies are not part of this: they may point
    /// back at the packages above.
    edges: Vec<BTreeMap<usize, DependencyKind>>,
    development: Vec<BTreeSet<usize>>,
    dependents: Vec<Vec<usize>>,
    /// Groups of packages that build on each other, lowest first. Most hold one package.
    groups: Vec<Vec<usize>>,
    depths: Vec<usize>,
}

impl Graph {
    pub(crate) fn of(packages: &[Package]) -> Self {
        let directories = packages.iter().enumerate()
            .map(|(at, package)| ((package.ecosystem, package.directory.as_str()), at)).collect::<BTreeMap<_, _>>();
        // Cargo finds a local package by its path only. The others also link one by its name.
        let names = packages.iter().enumerate().filter(|(_, package)| package.ecosystem != Ecosystem::Cargo)
            .map(|(at, package)| ((package.ecosystem, package.ecosystem.key(&package.name)), at)).collect::<BTreeMap<_, _>>();
        let mut edges = vec![BTreeMap::new(); packages.len()];
        let mut development = vec![BTreeSet::new(); packages.len()];
        for (at, package) in packages.iter().enumerate() {
            for dependency in &package.dependencies {
                let target = match &dependency.directory {
                    Some(directory) => directories.get(&(package.ecosystem, directory.as_str())),
                    None => names.get(&(package.ecosystem, package.ecosystem.key(&dependency.name))),
                };
                let Some(target) = target.copied().filter(|target| *target != at) else { continue };
                if dependency.kind == DependencyKind::Development {
                    development[at].insert(target);
                } else {
                    edges[at].entry(target).and_modify(|kind: &mut DependencyKind| *kind = (*kind).min(dependency.kind)).or_insert(dependency.kind);
                }
            }
        }
        let mut dependents = vec![Vec::new(); packages.len()];
        for (at, targets) in edges.iter().enumerate() {
            targets.keys().for_each(|target| dependents[*target].push(at));
        }
        let groups = groups(&edges);
        let mut depths = vec![0; packages.len()];
        for group in &groups {
            let below = group.iter().flat_map(|at| edges[*at].keys()).filter(|target| !group.contains(target));
            let depth = below.map(|target| depths[*target] + 1).max().unwrap_or(0);
            group.iter().for_each(|at| depths[*at] = depth);
        }
        Self { edges, development, dependents, groups, depths }
    }

    pub(crate) fn edges(&self, at: usize) -> &BTreeMap<usize, DependencyKind> {
        &self.edges[at]
    }

    pub(crate) fn development(&self, at: usize) -> &BTreeSet<usize> {
        &self.development[at]
    }

    pub(crate) fn dependents(&self, at: usize) -> &[usize] {
        &self.dependents[at]
    }

    /// The packages that only build on it for their tests, examples and tools.
    pub(crate) fn tested_by(&self, at: usize) -> impl Iterator<Item = usize> + '_ {
        self.development.iter().enumerate().filter(move |(_, targets)| targets.contains(&at)).map(|(by, _)| by)
    }

    /// The length of the longest way down. A package that builds on no other has none.
    pub(crate) fn depth(&self, at: usize) -> usize {
        self.depths[at]
    }

    /// Everything that the package builds on, with how many steps away it is.
    pub(crate) fn below(&self, at: usize) -> BTreeMap<usize, usize> {
        walk(at, |at| self.edges[at].keys().copied().collect())
    }

    /// Everything that builds on the package, with how many steps away it is.
    pub(crate) fn above(&self, at: usize) -> BTreeMap<usize, usize> {
        walk(at, |at| self.dependents[at].clone())
    }

    /// One shortest circle through each group of packages that build on each other.
    pub(crate) fn cycles(&self) -> Vec<Vec<usize>> {
        let circles = self.groups.iter().filter(|group| group.len() > 1).filter_map(|group| {
            let start = *group.iter().min()?;
            self.way(start, start)
        });
        circles.collect()
    }

    /// The shortest way from one package down to another, with both ends.
    pub(crate) fn way(&self, from: usize, to: usize) -> Option<Vec<usize>> {
        let mut before = BTreeMap::new();
        let mut open = VecDeque::from([from]);
        while let Some(at) = open.pop_front() {
            for target in self.edges[at].keys() {
                if *target == to {
                    let mut way = vec![to, at];
                    while way.last() != Some(&from) {
                        way.push(*before.get(way.last()?)?);
                    }
                    way.reverse();
                    return Some(way);
                }
                before.entry(*target).or_insert_with(|| { open.push_back(*target); at });
            }
        }
        None
    }
}

fn walk(start: usize, next: impl Fn(usize) -> Vec<usize>) -> BTreeMap<usize, usize> {
    let mut found = BTreeMap::new();
    let mut open = VecDeque::from([(start, 0)]);
    while let Some((at, steps)) = open.pop_front() {
        for target in next(at) {
            if target != start && !found.contains_key(&target) {
                found.insert(target, steps + 1);
                open.push_back((target, steps + 1));
            }
        }
    }
    found
}

/// The strongly connected components, each after those that it builds on (Tarjan).
fn groups(edges: &[BTreeMap<usize, DependencyKind>]) -> Vec<Vec<usize>> {
    const NEW: usize = usize::MAX;
    let (mut order, mut lowest) = (vec![NEW; edges.len()], vec![NEW; edges.len()]);
    let (mut stack, mut is_open, mut count) = (Vec::new(), vec![false; edges.len()], 0);
    let mut groups = Vec::new();
    for root in 0..edges.len() {
        if order[root] != NEW {
            continue;
        }
        // Each step holds a package and how many of its edges are done.
        let mut steps = vec![(root, 0)];
        while let Some((at, done)) = steps.pop() {
            if done == 0 {
                (order[at], lowest[at], is_open[at]) = (count, count, true);
                count += 1;
                stack.push(at);
            }
            if let Some(target) = edges[at].keys().nth(done) {
                steps.push((at, done + 1));
                if order[*target] == NEW {
                    steps.push((*target, 0));
                } else if is_open[*target] {
                    lowest[at] = lowest[at].min(order[*target]);
                }
                continue;
            }
            if let Some((above, _)) = steps.last() {
                lowest[*above] = lowest[*above].min(lowest[at]);
            }
            if lowest[at] == order[at] {
                let start = stack.iter().rposition(|member| *member == at).unwrap_or(0);
                let group = stack.split_off(start);
                group.iter().for_each(|member| is_open[*member] = false);
                groups.push(group);
            }
        }
    }
    groups
}

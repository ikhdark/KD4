//! Owns what a change does to the architecture: the difference between two states of a repository,
//! and what follows from it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use semver::Version;
use semver::VersionReq;
use serde::Serialize;

use crate::Architecture;
use crate::package::Dependency;
use crate::package::Ecosystem;
use crate::package::Package;

const MAX_NAMES: usize = 8;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// Packages build on each other now, and did not before.
    CycleClosed,
    /// A package got others below it that it did not reach before.
    ReachesMore,
    /// A requirement that no locked version meets.
    VersionConflict,
    /// A package asks for a version itself although its workspace offers one, or others ask for another.
    RequirementDiverges,
    TechnologyAdded,
    /// A lock pins another version beside the one that it had.
    VersionsSplit,
    PackageAdded,
    PackageRemoved,
    CycleOpened,
    ReachesLess,
    TechnologyRemoved,
    VersionsMerged,
}

impl FindingKind {
    /// Whether it is worth a word right after the edit that caused it.
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::CycleClosed | Self::ReachesMore | Self::VersionConflict | Self::RequirementDiverges | Self::TechnologyAdded
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub kind: FindingKind,
    /// The package, technology or circle that it is about.
    pub subject: String,
    pub effect: String,
}

#[derive(Serialize)]
pub struct Size {
    pub packages: usize,
    /// How often a package builds directly on another one.
    pub edges: usize,
    pub technologies: usize,
    pub locked: usize,
}

#[derive(Serialize)]
pub struct Comparison {
    /// Those that need attention first.
    pub findings: Vec<Finding>,
    pub before: Size,
    pub after: Size,
    pub unread: Vec<String>,
}

type Key = (Ecosystem, String);

/// What makes a package the same one in both states: its name, and where that is not enough its
/// directory. A package that moved keeps its identity.
type Identity = (Ecosystem, String, String);

/// The names that several packages of one state have.
struct Shared(BTreeSet<Key>);

impl Shared {
    fn of(states: [&Architecture; 2]) -> Self {
        let mut shared = BTreeSet::new();
        for state in states {
            let mut seen = BTreeSet::new();
            for package in &state.packages {
                let key = (package.ecosystem, package.name.clone());
                if !seen.insert(key.clone()) {
                    shared.insert(key);
                }
            }
        }
        Self(shared)
    }

    fn identity(&self, state: &Architecture, at: usize) -> Identity {
        let package = &state.packages[at];
        let is_shared = self.0.contains(&(package.ecosystem, package.name.clone()));
        (package.ecosystem, package.name.clone(), if is_shared { package.directory.clone() } else { String::new() })
    }

    fn identities(&self, state: &Architecture, places: impl IntoIterator<Item = usize>) -> BTreeSet<Identity> {
        places.into_iter().map(|at| self.identity(state, at)).collect()
    }
}
/// Names in a sentence.
fn list(names: &[String]) -> String {
    let more = names.len().saturating_sub(MAX_NAMES);
    let shown = names.iter().take(MAX_NAMES).cloned().collect::<Vec<_>>().join(", ");
    if more == 0 { shown } else { format!("{shown} and {more} more") }
}

fn counted(count: usize, one: &str) -> String {
    if count == 1 { format!("1 {one}") } else { format!("{count} {one}s") }
}

fn quoted(requirement: Option<&String>) -> String {
    requirement.map_or_else(|| "no version".to_owned(), |requirement| format!("\"{requirement}\""))
}

impl Architecture {
    fn size(&self) -> Size {
        let technologies = self.technologies().map(|(package, dependency)| (package.ecosystem, package.ecosystem.key(&dependency.name)));
        Size {
            packages: self.packages.len(),
            edges: (0..self.packages.len()).map(|at| self.graph.edges(at).len()).sum(),
            technologies: technologies.collect::<BTreeSet<_>>().len(),
            locked: self.locks.iter().map(|lock| lock.packages.len()).sum(),
        }
    }

    /// What changed from `before` to this state.
    pub fn compare(&self, before: &Self) -> Comparison {
        let (mut findings, shared) = (Vec::new(), Shared::of([before, self]));
        self.compare_packages(before, &shared, &mut findings);
        self.compare_cycles(before, &shared, &mut findings);
        self.compare_technologies(before, &mut findings);
        self.compare_locks(before, &mut findings);
        findings.sort_by(|left: &Finding, right| (left.kind, &left.subject).cmp(&(right.kind, &right.subject)));
        let unread = before.unread.iter().chain(&self.unread).cloned().collect::<BTreeSet<_>>();
        Comparison { findings, before: before.size(), after: self.size(), unread: unread.into_iter().collect() }
    }

    fn compare_packages(&self, before: &Self, shared: &Shared, findings: &mut Vec<Finding>) {
        let places = |state: &Self| (0..state.packages.len()).map(|at| (shared.identity(state, at), at)).collect::<BTreeMap<_, _>>();
        let (old, new) = (places(before), places(self));
        let below = |state: &Self, at: usize| shared.identities(state, state.graph.below(at).into_keys());
        for (identity, at) in &new {
            let subject = identity.1.clone();
            let Some(was) = old.get(identity) else {
                findings.push(Finding { kind: FindingKind::PackageAdded, subject, effect: self.introduce(*at) });
                continue;
            };
            let direct = |state: &Self, at: usize| shared.identities(state, state.graph.edges(at).keys().copied());
            let (direct_before, direct_after) = (direct(before, *was), direct(self, *at));
            let (below_before, below_after) = (below(before, *was), below(self, *at));
            // What the edges of one state that the other lacks lead to, and the other does not reach.
            let through = |state: &Self, places: &BTreeMap<Identity, usize>, edges: &BTreeSet<Identity>, other: &BTreeSet<Identity>, reached: &BTreeSet<Identity>| {
                let targets = edges.difference(other).filter_map(|target| Some((target, *places.get(target)?)));
                let led = targets.flat_map(|(target, at)| below(state, at).into_iter().chain([target.clone()]));
                led.filter(|target| target != identity && !reached.contains(target)).collect::<BTreeSet<_>>()
            };
            let names = |identities: &BTreeSet<Identity>| identities.iter().map(|identity| identity.1.clone()).collect::<Vec<_>>();
            let depth = match (before.graph.depth(*was), self.graph.depth(*at)) {
                (was, is) if was == is => String::new(),
                (was, is) => format!(" Its longest chain down goes from {was} to {is}."),
            };
            let reached = through(self, &new, &direct_after, &direct_before, &below_before);
            // A package that is new itself already names what builds on it.
            if reached.iter().any(|identity| old.contains_key(identity)) {
                let added = names(&direct_after.difference(&direct_before).cloned().collect());
                // Packages above that reached all of this already are not affected.
                let above = self.graph.above(*at).into_keys().filter(|above| {
                    old.get(&shared.identity(self, *above)).is_some_and(|was| !reached.is_subset(&below(before, *was)))
                });
                let above = self.names(above.filter(|above| above != at));
                let carried = match above.len() {
                    0 => String::new(),
                    1 => format!(" {} builds on it and now reaches more too.", above[0]),
                    count => format!(" {count} packages build on it and now reach more too: {}.", list(&above)),
                };
                let reached = names(&reached);
                let further = if reached == added {
                    "which it did not reach before".to_owned()
                } else {
                    format!("which puts {} below it that it did not reach before: {}", counted(reached.len(), "package"), list(&reached))
                };
                let effect = format!("now builds on {}, {further}.{depth}{carried}", list(&added));
                findings.push(Finding { kind: FindingKind::ReachesMore, subject: subject.clone(), effect });
            }
            let lost = through(before, &old, &direct_before, &direct_after, &below_after);
            if lost.iter().any(|identity| new.contains_key(identity)) {
                let removed = names(&direct_before.difference(&direct_after).cloned().collect());
                let effect = format!("no longer builds on {}, and no longer reaches {}.{depth}", list(&removed), list(&names(&lost)));
                findings.push(Finding { kind: FindingKind::ReachesLess, subject, effect });
            }
        }
        for (identity, at) in old.iter().filter(|(identity, _)| !new.contains_key(*identity)) {
            let effect = format!("package at {} is gone", before.packages[*at].directory);
            findings.push(Finding { kind: FindingKind::PackageRemoved, subject: identity.1.clone(), effect });
        }
    }

    /// What a new package builds on, and what builds on it.
    fn introduce(&self, at: usize) -> String {
        let (on, by) = (self.names(self.graph.edges(at).keys().copied()), self.names(self.graph.dependents(at).iter().copied()));
        let on = if on.is_empty() { "no other package".to_owned() } else { list(&on) };
        let programs = &self.packages[at].programs;
        let by = match by.len() {
            0 if programs.is_empty() => "Nothing builds on it yet".to_owned(),
            0 => format!("It makes {}", list(programs)),
            1 => format!("{} builds on it", by[0]),
            _ => format!("{} build on it", list(&by)),
        };
        format!("new package at {}; it builds on {on}. {by}.", self.packages[at].directory)
    }

    fn compare_cycles(&self, before: &Self, shared: &Shared, findings: &mut Vec<Finding>) {
        let circles = |state: &Self| {
            let circles = state.graph.cycles().into_iter().map(|way| (shared.identities(state, way.iter().copied()), way));
            circles.collect::<Vec<_>>()
        };
        let (old, new) = (circles(before), circles(self));
        let text = |architecture: &Self, way: &[usize]| way.iter().map(|at| architecture.name(*at)).collect::<Vec<_>>().join(" → ");
        for (members, way) in new.iter().filter(|(members, _)| !old.iter().any(|(known, _)| known == members)) {
            let effect = if members.iter().any(|(ecosystem, ..)| *ecosystem == Ecosystem::Cargo) {
                "these packages now build on each other, which Cargo refuses"
            } else {
                "these packages now build on each other"
            };
            findings.push(Finding { kind: FindingKind::CycleClosed, subject: text(self, way), effect: effect.into() });
        }
        for (_, way) in old.iter().filter(|(members, _)| !new.iter().any(|(known, _)| known == members)) {
            let effect = "these packages no longer build on each other in a circle".into();
            findings.push(Finding { kind: FindingKind::CycleOpened, subject: text(before, way), effect });
        }
    }

    /// What is declared of each technology.
    fn declared(&self) -> BTreeMap<Key, Vec<(&Package, &Dependency)>> {
        let mut declared = BTreeMap::<Key, Vec<_>>::new();
        for (package, dependency) in self.technologies() {
            declared.entry((package.ecosystem, package.ecosystem.key(&dependency.name))).or_default().push((package, dependency));
        }
        declared
    }

    /// The versions of a technology in the locks of these packages, with what brings each in.
    fn locked(&self, key: &Key, packages: &[&Package]) -> Vec<(String, Vec<String>)> {
        let locks = packages.iter().filter_map(|package| {
            self.lock_of(package.ecosystem, package.workspace.as_deref().unwrap_or(&package.directory))
        });
        // One lock can pin all of them.
        let locks = locks.map(|lock| (&lock.path, lock)).collect::<BTreeMap<_, _>>();
        let versions = locks.into_values().flat_map(|lock| {
            let dependents = lock.dependents();
            lock.named(&key.1).map(|at| {
                let by = dependents[at].iter().map(|by| lock.packages[*by].name.clone()).collect::<BTreeSet<_>>();
                (lock.packages[at].version.clone(), by.into_iter().collect())
            }).collect::<Vec<_>>()
        });
        versions.collect()
    }
    fn compare_technologies(&self, before: &Self, findings: &mut Vec<Finding>) {
        let (old, new) = (before.declared(), self.declared());
        let names = |declared: &[(&Package, &Dependency)]| {
            let names = declared.iter().map(|(package, _)| package.name.clone()).collect::<BTreeSet<_>>();
            names.into_iter().collect::<Vec<_>>()
        };
        for (key, declared) in &new {
            let subject = declared.first().map_or_else(|| key.1.clone(), |(_, dependency)| dependency.name.clone());
            let mut add = |kind, effect| findings.push(Finding { kind, subject: subject.clone(), effect });
            let was = old.get(key).map_or(&[][..], Vec::as_slice);
            if was.is_empty() {
                let pinned = before.locked(key, &declared.iter().map(|(package, _)| *package).collect::<Vec<_>>());
                let known = match pinned.first() {
                    None => "no lock for it held this package before".to_owned(),
                    Some((version, by)) if by.is_empty() => format!("the lock already held {version}"),
                    Some((version, by)) => format!("the lock already held {version}, for {}", list(by)),
                };
                add(FindingKind::TechnologyAdded, format!("first declared here, by {}; {known}.", list(&names(declared))));
            }
            let is_new = |package: &Package, dependency: &Dependency| !was.iter().any(|(known, old)| {
                known.name == package.name && old.requirement == dependency.requirement && old.is_inherited == dependency.is_inherited
            });
            let changed = declared.iter().copied().filter(|(package, dependency)| is_new(package, dependency)).collect::<Vec<_>>();
            for (package, dependency) in &changed {
                if let Some(offer) = self.offered(package, dependency) {
                    let workspace = crate::package::join(package.workspace.as_deref().unwrap_or_default(), "Cargo.toml");
                    add(FindingKind::RequirementDiverges, format!(
                        "{} asks for {} itself, while [workspace.dependencies] in {workspace} offers {}. `{}.workspace = true` keeps one version in one place.",
                        package.name, quoted(dependency.requirement.as_ref()), quoted(offer.as_ref()), dependency.name,
                    ));
                    continue;
                }
                let others = declared.iter().filter(|(other, known)| {
                    other.name != package.name && !is_new(other, known) && !known.is_inherited && known.requirement != dependency.requirement
                }).copied().collect::<Vec<_>>();
                if let Some((_, other)) = others.first().filter(|_| !dependency.is_inherited) {
                    add(FindingKind::RequirementDiverges, format!(
                        "{} asks for {}, while {} asks for {}.",
                        package.name, quoted(dependency.requirement.as_ref()), list(&names(&others)), quoted(other.requirement.as_ref()),
                    ));
                }
            }
            let refused = changed.iter().filter_map(|(package, dependency)| {
                let requirement = parsed(key.0, dependency.requirement.as_deref()?)?;
                let held = self.locked(key, &[*package]).into_iter().map(|(version, _)| version).collect::<Vec<_>>();
                (!held.is_empty() && !held.iter().any(|version| meets(&requirement, version))).then_some((*package, *dependency, held))
            });
            let refused = refused.collect::<Vec<_>>();
            if let Some((_, dependency, held)) = refused.first() {
                let asking = refused.iter().map(|(package, dependency, _)| (*package, *dependency)).collect::<Vec<_>>();
                add(FindingKind::VersionConflict, format!(
                    "{} asks for {}, which the locked {} does not meet. The lock has to move to another version or hold a second one.",
                    list(&names(&asking)), quoted(dependency.requirement.as_ref()), list(held),
                ));
            }
        }
        for (key, declared) in old.iter().filter(|(key, _)| !new.contains_key(key)) {
            let left = self.locked(key, &declared.iter().map(|(package, _)| *package).collect::<Vec<_>>()).into_iter().flat_map(|(_, by)| by).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
            let rest = if left.is_empty() { String::new() } else { format!(" The lock still holds it for {}.", list(&left)) };
            findings.push(Finding {
                kind: FindingKind::TechnologyRemoved,
                subject: declared.first().map_or_else(|| key.1.clone(), |(_, dependency)| dependency.name.clone()),
                effect: format!("no package declares it any more; {} did.{rest}", list(&names(declared))),
            });
        }
    }

    fn compare_locks(&self, before: &Self, findings: &mut Vec<Finding>) {
        for lock in &self.locks {
            let Some(old) = before.locks.iter().find(|old| old.path == lock.path) else { continue };
            let versions = |lock: &crate::lock::Lock, name: &str| {
                lock.named(name).map(|at| lock.packages[at].version.clone()).collect::<BTreeSet<_>>()
            };
            let dependents = lock.dependents();
            let (split, was_split) = (lock.split_versions(), old.split_versions());
            for (name, places) in &split {
                let was = versions(old, name);
                let added = places.iter().filter(|at| !was.contains(&lock.packages[**at].version)).collect::<Vec<_>>();
                if was.is_empty() || was.len() >= places.len() || added.is_empty() {
                    continue;
                }
                let reasons = added.iter().map(|at| {
                    let by = dependents[**at].iter().map(|by| lock.packages[*by].name.clone()).collect::<BTreeSet<_>>();
                    format!("{} for {}", lock.packages[**at].version, list(&by.into_iter().collect::<Vec<_>>()))
                });
                let effect = format!("{} now also pins {}, beside {}.", lock.path, reasons.collect::<Vec<_>>().join("; "), list(&was.into_iter().collect::<Vec<_>>()));
                findings.push(Finding { kind: FindingKind::VersionsSplit, subject: (*name).to_owned(), effect });
            }
            for name in was_split.keys().filter(|name| versions(lock, name).len() == 1) {
                let effect = format!("{} pins one version again, {}.", lock.path, list(&versions(lock, name).into_iter().collect::<Vec<_>>()));
                findings.push(Finding { kind: FindingKind::VersionsMerged, subject: (*name).to_owned(), effect });
            }
        }
    }
}

/// None for a requirement that is not a plain range of versions.
fn parsed(ecosystem: Ecosystem, text: &str) -> Option<VersionReq> {
    match ecosystem {
        Ecosystem::Cargo => VersionReq::parse(text).ok(),
        // npm reads a bare version as exactly that one.
        Ecosystem::Npm if Version::parse(text).is_ok() => VersionReq::parse(&format!("={text}")).ok(),
        Ecosystem::Npm if text.starts_with(['^', '~']) && !text.contains([' ', '|']) => VersionReq::parse(text).ok(),
        Ecosystem::Npm | Ecosystem::Python => None,
    }
}

fn meets(requirement: &VersionReq, version: &str) -> bool {
    // A version that cannot be read is not held against the requirement.
    Version::parse(version).map_or(true, |version| requirement.matches(&version))
}

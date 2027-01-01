//! Which files and packages depend on each other, directly and through others.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;

use super::cap;
use super::is_zero;
use super::select::SelectError;
use super::select::file_index;
use crate::graph::Graph;

const PER_LEVEL: usize = 60;
const CYCLE: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    /// What the unit needs.
    Dependencies,
    /// What needs the unit.
    Dependents,
}

#[derive(serde::Serialize)]
pub struct Dependencies {
    pub of: String,
    /// What the unit needs.
    pub dependencies: Reached,
    /// What needs the unit.
    pub dependents: Reached,
    /// Units that need this one and are needed by it, so they cannot be built or read apart.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cycle_with: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub cycle_omitted: usize,
}

#[derive(serde::Serialize)]
pub struct Reached {
    pub total: usize,
    /// By distance: level 1 holds the direct ones.
    pub levels: Vec<Level>,
}

#[derive(serde::Serialize)]
pub struct Level {
    pub distance: u32,
    pub units: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub omitted: usize,
}

/// `unit` is a package name or a file path.
pub fn dependencies(graph: &Graph, unit: &str, depth: Option<u32>) -> Result<Dependencies, SelectError> {
    let depth = depth.unwrap_or(u32::MAX);
    if let Some(index) = graph.packages.iter().position(|package| package.name == unit) {
        let by_name: HashMap<&str, u32> =
            graph.packages.iter().enumerate().map(|(index, package)| (package.name.as_str(), index as u32)).collect();
        let edges = graph.packages.iter().enumerate().flat_map(|(from, package)| {
            let by_name = &by_name;
            package.dependencies.iter().filter_map(move |name| Some((from as u32, *by_name.get(name.as_str())?)))
        });
        let links = Links::new(edges);
        return Ok(answer(&links, index as u32, depth, |index| graph.packages[index as usize].name.clone()));
    }
    let file = file_index(graph, unit).ok_or_else(|| SelectError::UnknownPath { path: unit.to_owned() })?;
    let from_uses = graph
        .incoming
        .iter()
        .filter(|edge| edge.confidence == crate::graph::Confidence::Resolved)
        .map(|edge| (edge.file, graph.file_of[edge.to as usize]));
    let from_imports = graph
        .imported_at
        .iter()
        .flat_map(|(sym, places)| places.iter().map(|(file, _)| (*file, graph.file_of[*sym as usize])));
    let links = Links::new(from_uses.chain(from_imports));
    Ok(answer(&links, file, depth, |index| graph.files[index as usize].path.to_string()))
}

struct Links {
    needs: BTreeMap<u32, BTreeSet<u32>>,
    needed_by: BTreeMap<u32, BTreeSet<u32>>,
}

impl Links {
    fn new(edges: impl Iterator<Item = (u32, u32)>) -> Self {
        let mut links = Self { needs: BTreeMap::new(), needed_by: BTreeMap::new() };
        for (from, to) in edges {
            if from != to {
                links.needs.entry(from).or_default().insert(to);
                links.needed_by.entry(to).or_default().insert(from);
            }
        }
        links
    }

    fn distances(&self, start: u32, direction: Direction) -> BTreeMap<u32, u32> {
        let links = match direction {
            Direction::Dependencies => &self.needs,
            Direction::Dependents => &self.needed_by,
        };
        let mut distances = BTreeMap::from([(start, 0)]);
        let mut pending = VecDeque::from([start]);
        while let Some(unit) = pending.pop_front() {
            let distance = distances.get(&unit).copied().unwrap_or(0);
            for &next in links.get(&unit).into_iter().flatten() {
                distances.entry(next).or_insert_with(|| {
                    pending.push_back(next);
                    distance + 1
                });
            }
        }
        distances.remove(&start);
        distances
    }
}

fn answer(links: &Links, unit: u32, depth: u32, name: impl Fn(u32) -> String) -> Dependencies {
    let found = links.distances(unit, Direction::Dependencies);
    let back = links.distances(unit, Direction::Dependents);
    let mut cycle_with: Vec<String> = found.keys().filter(|unit| back.contains_key(unit)).map(|unit| name(*unit)).collect();
    let cycle_omitted = cap(&mut cycle_with, CYCLE);
    let reached = |found: &BTreeMap<u32, u32>| {
        let mut levels: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        for (&unit, &distance) in found {
            if distance <= depth {
                levels.entry(distance).or_default().push(name(unit));
            }
        }
        let levels = levels
            .into_iter()
            .map(|(distance, mut units)| {
                units.sort();
                let omitted = cap(&mut units, PER_LEVEL);
                Level { distance, units, omitted }
            })
            .collect();
        Reached { total: found.len(), levels }
    };
    Dependencies { of: name(unit), dependencies: reached(&found), dependents: reached(&back), cycle_with, cycle_omitted }
}

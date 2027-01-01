//! Follows values through the flow graph from the seeds until nothing new is reached.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use super::Approximation;
use super::Direction;
use super::FlowError;
use super::dependence::Control;
use super::dependence::Guard;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::VarId;
use super::graph::VarKind;
use super::reaching::Reaching;
use super::reaching::Writers;

/// Why a step is in the slice, weakest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reach {
    #[default]
    None,
    /// Shown, but what it depends on or affects is not followed.
    Shown,
    /// It decides, or is decided by, a condition of the slice.
    Condition,
    /// The value itself flows through it.
    Value,
}

/// Where the closure starts in one step.
pub(super) struct SeedNode {
    pub node: NodeId,
    /// Positions in the step's reads; `None` is all of them.
    pub uses: Option<Vec<usize>>,
    /// Places the step writes; `None` is all of them.
    pub defs: Option<Vec<PlaceId>>,
}

pub(super) struct Seeds {
    pub nodes: Vec<SeedNode>,
    pub names: Vec<Box<str>>,
}

/// What the closure found, by step.
pub(super) struct Reached {
    pub reach: Vec<Reach>,
    /// Followed reads of each step.
    pub uses: Vec<Vec<(usize, Reach)>>,
    /// Places each step writes that matter to the slice.
    pub written: Vec<Vec<PlaceId>>,
    /// Pairs of (reading step, writing step), sorted.
    pub links: Vec<(NodeId, NodeId)>,
    /// Reads whose place may hold what it held before the function ran.
    pub from_entry: Vec<(NodeId, usize)>,
    pub assumed: super::graph::Assumptions,
}

impl Reached {
    fn new(count: usize) -> Self {
        Self {
            reach: vec![Reach::None; count],
            uses: vec![Vec::new(); count],
            written: vec![Vec::new(); count],
            links: Vec::new(),
            from_entry: Vec::new(),
            assumed: super::graph::Assumptions::default(),
        }
    }

    /// True when the step was not known to be reached this strongly.
    fn raise(&mut self, node: NodeId, reach: Reach) -> bool {
        let known = &mut self.reach[node as usize];
        let stronger = *known < reach;
        *known = (*known).max(reach);
        stronger
    }

    fn write(&mut self, node: NodeId, place: PlaceId) {
        let written = &mut self.written[node as usize];
        if !written.contains(&place) {
            written.push(place);
        }
    }
}

pub(super) struct Flow<'g> {
    pub graph: &'g Graph,
    reaching: Reaching<'g>,
    control: Control<'g>,
    /// The innermost nested function around each step.
    nested_in: Vec<Option<u32>>,
    /// The variables that hold each nested function.
    holders: HashMap<u32, Vec<VarId>>,
    writers: HashMap<(NodeId, usize), Rc<Writers>>,
    guards: HashMap<NodeId, Rc<[Guard]>>,
    deadline: Instant,
}

impl<'g> Flow<'g> {
    pub fn new(graph: &'g Graph, deadline: Instant) -> Self {
        let mut nested_in = vec![None; graph.nodes.len()];
        // Inner functions start later, so they overwrite the ones around them.
        for (function, steps) in graph.nested.iter().enumerate() {
            nested_in[steps.start as usize..steps.end as usize].fill(Some(function as u32));
        }
        let mut holders: HashMap<u32, Vec<VarId>> = HashMap::new();
        for (var, variable) in graph.places.vars.iter().enumerate() {
            if let Some(function) = variable.function {
                holders.entry(function).or_default().push(var as VarId);
            }
        }
        Self {
            nested_in,
            holders,
            graph,
            reaching: Reaching::new(graph, deadline),
            control: Control::new(graph),
            writers: HashMap::new(),
            guards: HashMap::new(),
            deadline,
        }
    }

    pub fn guards(&mut self, node: NodeId) -> Rc<[Guard]> {
        let control = &self.control;
        Rc::clone(self.guards.entry(node).or_insert_with(|| control.guards(node).into()))
    }

    /// The steps that read number `index` of `node` can get its value from.
    pub fn writers(&mut self, node: NodeId, index: usize) -> Result<Rc<Writers>, FlowError> {
        if let Some(known) = self.writers.get(&(node, index)) {
            return Ok(Rc::clone(known));
        }
        let found = match self.graph.nodes[node as usize].uses.get(index) {
            Some(read) => Rc::new(self.reaching.writers(node, read)?),
            None => Rc::new(Writers::default()),
        };
        self.writers.insert((node, index), Rc::clone(&found));
        Ok(found)
    }

    /// The steps that hold or use a nested function whose write at `writer` is seen at `reader`
    /// outside of it. They decide whether the write happens.
    fn runners(&self, writer: NodeId, reader: NodeId) -> Vec<NodeId> {
        let Some(function) = self.nested_in[writer as usize] else { return Vec::new() };
        if self.graph.nested[function as usize].contains(&reader) {
            return Vec::new();
        }
        let holders = self.holders.get(&function).map(Vec::as_slice).unwrap_or_default();
        holders.iter().flat_map(|&var| self.reaching.readers(var)).copied().collect()
    }

    fn check_deadline(&self) -> Result<(), FlowError> {
        if Instant::now() >= self.deadline { Err(FlowError::DeadlineExceeded) } else { Ok(()) }
    }

    pub fn close(&mut self, seeds: &Seeds, direction: Direction) -> Result<Reached, FlowError> {
        let mut reached = match direction {
            Direction::Backward => self.backward(seeds),
            Direction::Forward => self.forward(seeds),
        }?;
        reached.links.sort_unstable();
        reached.links.dedup();
        Ok(reached)
    }

    fn backward(&mut self, seeds: &Seeds) -> Result<Reached, FlowError> {
        let graph = self.graph;
        let mut reached = Reached::new(graph.nodes.len());
        let mut exits = Vec::new();
        let mut open: Vec<(NodeId, Option<Vec<usize>>, Reach)> = Vec::new();
        for seed in &seeds.nodes {
            reached.raise(seed.node, if seed.uses.is_none() { Reach::Value } else { Reach::Shown });
            if seed.uses.is_none() {
                for def in &graph.nodes[seed.node as usize].defs {
                    reached.write(seed.node, def.place);
                }
            }
            open.push((seed.node, seed.uses.clone(), Reach::Value));
        }
        while let Some((node, only, reach)) = open.pop() {
            self.check_deadline()?;
            let step = &graph.nodes[node as usize];
            reached.assumed.merge(step.assumed);
            let uses = only.unwrap_or_else(|| (0..step.uses.len()).collect());
            for index in uses {
                let known = reached.uses[node as usize].iter_mut().find(|(own, _)| *own == index);
                let first = known.is_none();
                match known {
                    Some((_, own)) if *own >= reach => continue,
                    Some((_, own)) => *own = reach,
                    None => reached.uses[node as usize].push((index, reach)),
                }
                let writers = self.writers(node, index)?;
                let place = step.uses[index].place;
                if first && writers.from_entry {
                    reached.from_entry.push((node, index));
                }
                for &writer in &writers.nodes {
                    if first {
                        reached.links.push((node, writer));
                        let named = graph.places.variable(place).kind != VarKind::Temporary;
                        for runner in if named { self.runners(writer, node) } else { Vec::new() } {
                            reached.assumed.add(Approximation::NestedFunctionRunsAtAnyTime);
                            reached.links.push((writer, runner));
                            if reached.raise(runner, Reach::Condition) {
                                open.push((runner, None, Reach::Condition));
                            }
                        }
                    }
                    for def in &graph.nodes[writer as usize].defs {
                        if graph.places.overlaps(def.place, place) {
                            reached.write(writer, def.place);
                        }
                    }
                    if reached.raise(writer, reach) {
                        open.push((writer, None, reach));
                    }
                }
            }
            if let Some(body) = &step.thrown_in {
                reached.assumed.add(Approximation::AnyCallInTryMayThrow);
                for thrower in body.clone().filter(|&thrower| graph.nodes[thrower as usize].call.is_some()) {
                    reached.links.push((node, thrower));
                    reached.raise(thrower, Reach::Shown);
                }
            }
            for &guard in self.guards(node).iter() {
                if guard.early_exit {
                    reached.raise(guard.node, Reach::Shown);
                    exits.push(guard.node);
                } else if reached.raise(guard.node, Reach::Condition) {
                    open.push((guard.node, None, Reach::Condition));
                }
            }
        }
        if exits.iter().any(|&guard| reached.reach[guard as usize] == Reach::Shown) {
            reached.assumed.add(Approximation::EarlyExitConditionsNotExpanded);
        }
        Ok(reached)
    }

    fn forward(&mut self, seeds: &Seeds) -> Result<Reached, FlowError> {
        let graph = self.graph;
        let mut reached = Reached::new(graph.nodes.len());
        // Steps whose writes carry the value, with the places that do.
        let mut open: Vec<(NodeId, Vec<PlaceId>, Reach)> = Vec::new();
        for seed in &seeds.nodes {
            reached.raise(seed.node, Reach::Value);
            for &index in seed.uses.iter().flatten() {
                reached.uses[seed.node as usize].push((index, Reach::Value));
            }
            let all = || graph.nodes[seed.node as usize].defs.iter().map(|def| def.place).collect();
            let defs = seed.defs.clone().unwrap_or_else(all);
            // Several reads of one step carry the value on only once.
            if !open.iter().rev().take(1).any(|(node, known, _)| *node == seed.node && *known == defs) {
                open.push((seed.node, defs, Reach::Value));
            }
        }
        while let Some((node, places, reach)) = open.pop() {
            self.check_deadline()?;
            let step = &graph.nodes[node as usize];
            reached.assumed.merge(step.assumed);
            for &place in &places {
                reached.write(node, place);
                let readers = self.reaching.readers(graph.places.var(place)).to_vec();
                for reader in readers {
                    for (index, read) in graph.nodes[reader as usize].uses.iter().enumerate() {
                        if !graph.places.overlaps(read.place, place) || self.writers(reader, index)?.nodes.binary_search(&node).is_err() {
                            continue;
                        }
                        reached.links.push((reader, node));
                        match reached.uses[reader as usize].iter_mut().find(|(own, _)| *own == index) {
                            Some((_, own)) => *own = (*own).max(reach),
                            None => reached.uses[reader as usize].push((index, reach)),
                        }
                        if reached.raise(reader, reach) {
                            open.push((reader, all_written(graph, reader), reach));
                        }
                    }
                }
            }
            if matches!(step.kind, NodeKind::Condition | NodeKind::Arm) {
                for inside in self.control.guarded(node) {
                    if reached.raise(inside, Reach::Condition) {
                        open.push((inside, all_written(graph, inside), Reach::Condition));
                    }
                }
                if self.control.exits_early(node) {
                    reached.assumed.add(Approximation::CodeAfterEarlyExitNotListed);
                }
            }
        }
        let decides_nested = graph.nodes.iter().zip(&reached.uses).any(|(step, followed)| {
            let holds = |index: usize| graph.places.variable(step.uses[index].place).function.is_some();
            step.call.is_some() && !followed.is_empty()
                && (0..step.uses.len()).any(|index| holds(index) && !followed.iter().any(|(own, _)| *own == index))
        });
        if decides_nested {
            reached.assumed.add(Approximation::NestedFunctionRunsAtAnyTime);
        }
        for (handler, step) in graph.nodes.iter().enumerate() {
            let Some(body) = &step.thrown_in else { continue };
            let thrower = body.clone().find(|&node| {
                graph.nodes[node as usize].call.is_some() && reached.reach[node as usize] == Reach::Value
            });
            if let Some(thrower) = thrower {
                reached.assumed.add(Approximation::AnyCallInTryMayThrow);
                reached.links.push((handler as NodeId, thrower));
                reached.raise(handler as NodeId, Reach::Shown);
            }
        }
        Ok(reached)
    }

    /// The reads that see the same value as read `index` of `node`, at or after it.
    pub fn same_value(&mut self, node: NodeId, index: usize) -> Result<Vec<(NodeId, usize)>, FlowError> {
        let graph = self.graph;
        let place = graph.nodes[node as usize].uses[index].place;
        let sources = self.writers(node, index)?;
        let after = self.leads_to(vec![node], true);
        let mut found = vec![(node, index)];
        for reader in self.reaching.readers(graph.places.var(place)).to_vec() {
            if reader == node || !after[reader as usize] {
                continue;
            }
            for (other, read) in graph.nodes[reader as usize].uses.iter().enumerate() {
                if !graph.places.overlaps(read.place, place) {
                    continue;
                }
                let writers = self.writers(reader, other)?;
                if writers.nodes.iter().any(|writer| sources.nodes.binary_search(writer).is_ok())
                    || writers.from_entry && sources.from_entry
                {
                    found.push((reader, other));
                }
            }
        }
        Ok(found)
    }

    /// For every step, whether control can go from one of `nodes` to it, or from it to one of them.
    pub fn leads_to(&self, nodes: Vec<NodeId>, forward: bool) -> Vec<bool> {
        let mut next: Vec<Vec<NodeId>> = vec![Vec::new(); self.graph.nodes.len()];
        for &(from, to, kind) in &self.graph.edges {
            if !matches!(kind, super::graph::EdgeKind::Resume | super::graph::EdgeKind::Endless) {
                let (from, to) = if forward { (from, to) } else { (to, from) };
                next[from as usize].push(to);
            }
        }
        let mut seen = vec![false; next.len()];
        let mut open = nodes;
        while let Some(node) = open.pop() {
            if !std::mem::replace(&mut seen[node as usize], true) {
                open.extend(&next[node as usize]);
            }
        }
        seen
    }

    /// The names behind a read, looking through inner expressions.
    pub fn names(&mut self, node: NodeId, index: usize) -> Result<Vec<Box<str>>, FlowError> {
        let graph = self.graph;
        let mut names = Vec::new();
        let mut open = vec![(node, index)];
        // Inner expressions form a tree of the one statement, so this stays small.
        for _ in 0..256 {
            let Some((node, index)) = open.pop() else { break };
            let Some(read) = graph.nodes[node as usize].uses.get(index) else { continue };
            if graph.places.variable(read.place).kind != VarKind::Temporary {
                let name = graph.places.text(read.place);
                if !names.contains(&name) {
                    names.push(name);
                }
                continue;
            }
            for &writer in &self.writers(node, index)?.nodes {
                open.extend((0..graph.nodes[writer as usize].uses.len()).map(|index| (writer, index)));
            }
        }
        Ok(names)
    }
}

fn all_written(graph: &Graph, node: NodeId) -> Vec<PlaceId> {
    graph.nodes[node as usize].defs.iter().map(|def| def.place).collect()
}

/// The reads of `node` that `slot` passes on.
pub(super) fn slot_uses(graph: &Graph, node: NodeId, slot: Slot) -> Vec<usize> {
    let uses = &graph.nodes[node as usize].uses;
    (0..uses.len()).filter(|&index| uses[index].slot == slot).collect()
}

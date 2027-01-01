//! Finds the writes that reach each read.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use super::FlowError;
use super::graph::EdgeKind;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::PlaceId;
use super::graph::Use;
use super::graph::VarId;
use super::graph::VarKind;

/// The steps whose writes reach one read.
#[derive(Default)]
pub(super) struct Writers {
    /// Sorted.
    pub nodes: Vec<NodeId>,
    /// Some path from the function's start writes nothing to the place.
    pub from_entry: bool,
}

pub(super) struct Reaching<'g> {
    graph: &'g Graph,
    deadline: Instant,
    /// For each node, the run of steps that always execute together around it.
    block_of: Vec<u32>,
    blocks: Vec<std::ops::Range<NodeId>>,
    before: Vec<Vec<u32>>,
    /// For each variable, the nodes that write it, in order.
    writes: Vec<Vec<NodeId>>,
    /// For each variable, the nodes that read it, in order.
    reads: Vec<Vec<NodeId>>,
    known: HashMap<(PlaceId, u32), Rc<Writers>>,
    visited: Vec<u32>,
    walk: u32,
}

impl<'g> Reaching<'g> {
    pub fn new(graph: &'g Graph, deadline: Instant) -> Self {
        let count = graph.nodes.len();
        let mut before: Vec<Vec<NodeId>> = vec![Vec::new(); count];
        let mut after = vec![0u32; count];
        for &(from, to, kind) in &graph.edges {
            if matches!(kind, EdgeKind::Normal | EdgeKind::Leave | EdgeKind::Raise) {
                before[to as usize].push(from);
                after[from as usize] += 1;
            }
        }
        let mut block_of = vec![0u32; count];
        let mut blocks: Vec<std::ops::Range<NodeId>> = Vec::new();
        for node in 0..count {
            let joins = node > 0 && before[node][..] == [node as NodeId - 1] && after[node - 1] == 1;
            match blocks.last_mut() {
                Some(block) if joins => block.end = node as NodeId + 1,
                _ => blocks.push(node as NodeId..node as NodeId + 1),
            }
            block_of[node] = blocks.len() as u32 - 1;
        }
        let before = blocks.iter()
            .map(|block| {
                let mut from: Vec<u32> = before[block.start as usize].iter().map(|&node| block_of[node as usize]).collect();
                from.sort_unstable();
                from.dedup();
                from
            })
            .collect();
        let mut writes = vec![Vec::new(); graph.places.vars.len()];
        let mut reads = vec![Vec::new(); graph.places.vars.len()];
        for (id, node) in graph.nodes.iter().enumerate() {
            for def in &node.defs {
                push_last(&mut writes[graph.places.var(def.place) as usize], id as NodeId);
            }
            for read in &node.uses {
                push_last(&mut reads[graph.places.var(read.place) as usize], id as NodeId);
            }
        }
        let visited = vec![0; blocks.len()];
        Self { graph, deadline, block_of, blocks, before, writes, reads, known: HashMap::new(), visited, walk: 0 }
    }

    pub fn readers(&self, var: VarId) -> &[NodeId] {
        &self.reads[var as usize]
    }

    /// Scan one block upwards from `end`. True when a write there replaces the whole place.
    fn scan(&self, place: PlaceId, start: NodeId, end: NodeId, found: &mut Writers) -> bool {
        let writes = &self.writes[self.graph.places.var(place) as usize];
        let first = writes.partition_point(|&node| node < start);
        let last = writes.partition_point(|&node| node < end);
        for &node in writes[first..last].iter().rev() {
            let mut replaced = false;
            for def in &self.graph.nodes[node as usize].defs {
                if self.graph.places.overlaps(def.place, place) {
                    found.nodes.push(node);
                    replaced |= def.strong && self.graph.places.contains(def.place, place);
                }
            }
            if replaced {
                return true;
            }
        }
        false
    }

    /// The writes that reach the start of `block`.
    fn entering(&mut self, place: PlaceId, block: u32) -> Result<Rc<Writers>, FlowError> {
        if let Some(known) = self.known.get(&(place, block)) {
            return Ok(Rc::clone(known));
        }
        if Instant::now() >= self.deadline {
            return Err(FlowError::DeadlineExceeded);
        }
        self.walk += 1;
        let mut found = Writers { nodes: Vec::new(), from_entry: block == 0 };
        let mut open = self.before[block as usize].clone();
        while let Some(block) = open.pop() {
            if std::mem::replace(&mut self.visited[block as usize], self.walk) == self.walk {
                continue;
            }
            let range = self.blocks[block as usize].clone();
            if !self.scan(place, range.start, range.end, &mut found) {
                found.from_entry |= block == 0;
                open.extend(&self.before[block as usize]);
            }
        }
        found.nodes.sort_unstable();
        found.nodes.dedup();
        let found = Rc::new(found);
        self.known.insert((place, block), Rc::clone(&found));
        Ok(found)
    }

    /// The steps that `read`, at `node`, can get its value from.
    pub fn writers(&mut self, node: NodeId, read: &Use) -> Result<Writers, FlowError> {
        let mut found = Writers::default();
        let block = self.block_of[node as usize];
        let start = self.blocks[block as usize].start;
        if !self.scan(read.place, start, node, &mut found) {
            let earlier = self.entering(read.place, block)?;
            found.from_entry = earlier.from_entry;
            found.nodes.extend(&earlier.nodes);
        }
        let places = &self.graph.places;
        // Nested functions may run later than they are written.
        for &node in &self.writes[places.var(read.place) as usize] {
            let late = self.graph.nodes[node as usize].defs.iter()
                .any(|def| (def.anytime || read.anytime) && places.overlaps(def.place, read.place));
            if late {
                found.nodes.push(node);
            }
        }
        found.nodes.sort_unstable();
        found.nodes.dedup();
        found.from_entry |= read.anytime && places.variable(read.place).kind == VarKind::Outer;
        Ok(found)
    }
}

fn push_last(list: &mut Vec<NodeId>, node: NodeId) {
    if list.last() != Some(&node) {
        list.push(node);
    }
}

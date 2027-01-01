//! Finds the conditions that decide whether a step runs, from post-dominance on the flow graph.

use super::graph::EdgeKind;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::NodeKind;

const NONE: u32 = u32::MAX;

/// Which step every path to the exit must still pass.
struct PostDominance {
    parent: Vec<NodeId>,
    /// Nodes inside a subtree have numbers inside its root's range.
    first: Vec<u32>,
    last: Vec<u32>,
    /// Edges out of nodes with several successors, sorted.
    branches: Vec<(NodeId, NodeId)>,
}

impl PostDominance {
    fn new(graph: &Graph, follows: fn(EdgeKind) -> bool) -> Self {
        let count = graph.nodes.len();
        let mut edges: Vec<(NodeId, NodeId)> =
            graph.edges.iter().filter(|edge| follows(edge.2)).map(|&(from, to, _)| (from, to)).collect();
        edges.sort_unstable();
        edges.dedup();
        let mut after: Vec<Vec<NodeId>> = vec![Vec::new(); count];
        let mut before: Vec<Vec<NodeId>> = vec![Vec::new(); count];
        for &(from, to) in &edges {
            after[from as usize].push(to);
            before[to as usize].push(from);
        }
        // Order the nodes so that each comes after everything that follows it.
        let mut order = Vec::with_capacity(count);
        let mut rank = vec![NONE; count];
        let mut seen = vec![false; count];
        let mut stack = vec![(graph.exit, 0usize)];
        if let Some(exit) = seen.get_mut(graph.exit as usize) {
            *exit = true;
        }
        while let Some((node, next)) = stack.pop() {
            match before[node as usize].get(next) {
                Some(&from) => {
                    stack.push((node, next + 1));
                    if !std::mem::replace(&mut seen[from as usize], true) {
                        stack.push((from, 0));
                    }
                }
                None => {
                    rank[node as usize] = order.len() as u32;
                    order.push(node);
                }
            }
        }
        let mut parent = vec![NONE; count];
        if let Some(own) = parent.get_mut(graph.exit as usize) {
            *own = graph.exit;
        }
        let mut changed = true;
        while changed {
            changed = false;
            for &node in order.iter().rev() {
                if node == graph.exit {
                    continue;
                }
                let mut best = NONE;
                for &next in &after[node as usize] {
                    if parent[next as usize] == NONE {
                        continue;
                    }
                    best = if best == NONE { next } else { meet(&parent, &rank, best, next) };
                }
                if best != NONE && parent[node as usize] != best {
                    parent[node as usize] = best;
                    changed = true;
                }
            }
        }
        let (first, last) = number(&parent, graph.exit);
        let branches = edges.into_iter().filter(|&(from, _)| after[from as usize].len() > 1).collect();
        Self { parent, first, last, branches }
    }

    fn branches_of(&self, node: NodeId) -> &[(NodeId, NodeId)] {
        let first = self.branches.partition_point(|&(from, _)| from < node);
        let count = self.branches[first..].partition_point(|&(from, _)| from == node);
        &self.branches[first..first + count]
    }

    /// Every path from `node` to the exit passes `by`, or they are the same.
    fn dominated(&self, node: NodeId, by: NodeId) -> bool {
        let number = self.first[node as usize];
        number != NONE && self.first[by as usize] != NONE
            && self.first[by as usize] <= number && number <= self.last[by as usize]
    }

    /// The steps that run only when `from` continues to `to`, nearest first.
    fn decided(&self, from: NodeId, to: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let stop = self.parent[from as usize];
        let mut next = to;
        std::iter::from_fn(move || {
            if next == stop || next == NONE {
                return None;
            }
            let node = next;
            let parent = self.parent[node as usize];
            next = if parent == node { NONE } else { parent };
            Some(node)
        })
    }
}

fn meet(parent: &[NodeId], rank: &[u32], mut left: NodeId, mut right: NodeId) -> NodeId {
    while left != right {
        while rank[left as usize] < rank[right as usize] {
            left = parent[left as usize];
        }
        while rank[right as usize] < rank[left as usize] {
            right = parent[right as usize];
        }
    }
    left
}

/// Number the tree so that each subtree is one range.
fn number(parent: &[NodeId], root: NodeId) -> (Vec<u32>, Vec<u32>) {
    let mut children: Vec<Vec<NodeId>> = vec![Vec::new(); parent.len()];
    for (node, &up) in parent.iter().enumerate() {
        if up != NONE && up as usize != node {
            children[up as usize].push(node as NodeId);
        }
    }
    let mut first = vec![NONE; parent.len()];
    let mut last = vec![0; parent.len()];
    let mut count = 0;
    let mut stack = vec![(root, false)];
    while let Some((node, done)) = stack.pop() {
        if done {
            last[node as usize] = count - 1;
            continue;
        }
        first[node as usize] = count;
        count += 1;
        stack.push((node, true));
        stack.extend(children[node as usize].iter().map(|&child| (child, false)));
    }
    (first, last)
}

/// One condition that decides whether a step runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Guard {
    pub node: NodeId,
    /// The step is not inside the condition's branch: another branch left the function.
    pub early_exit: bool,
}

pub(super) struct Control<'g> {
    graph: &'g Graph,
    /// Returns and throws leave, as they do when the function runs.
    real: PostDominance,
    /// Returns and throws fall through, which leaves only the nesting of the source.
    nested: PostDominance,
    /// The edges into match arms and switch cases, as (arm, from), sorted.
    into_arms: Vec<(NodeId, NodeId)>,
}

impl<'g> Control<'g> {
    pub fn new(graph: &'g Graph) -> Self {
        let nested = PostDominance::new(graph, |kind| matches!(kind, EdgeKind::Normal | EdgeKind::Resume | EdgeKind::Endless));
        let mut into_arms: Vec<(NodeId, NodeId)> = nested.branches.iter()
            .filter(|&&(_, to)| graph.nodes[to as usize].kind == NodeKind::Arm).map(|&(from, to)| (to, from)).collect();
        into_arms.sort_unstable();
        Self {
            graph,
            nested,
            into_arms,
            real: PostDominance::new(graph, |kind| matches!(kind, EdgeKind::Normal | EdgeKind::Leave | EdgeKind::Endless)),
        }
    }

    /// The step to name when `from` goes on to `to`: the arm, if it chose one.
    fn named(&self, from: NodeId, to: NodeId, node: NodeId) -> NodeId {
        let arm = self.graph.nodes[to as usize].kind == NodeKind::Arm;
        if arm && to != node { to } else { from }
    }

    fn direct(&self, tree: &PostDominance, node: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        for &(from, to) in &tree.branches {
            if tree.dominated(to, node) && (!tree.dominated(from, node) || from == node) {
                let guard = self.named(from, to, node);
                if guard != node && !found.contains(&guard) {
                    found.push(guard);
                }
            }
        }
        found
    }

    /// Conditions only: steps that merely join or split paths hand over to their own guards.
    /// The second list holds the handlers that leave before `node` when something throws.
    fn conditions(&self, tree: &PostDominance, node: NodeId) -> (Vec<NodeId>, Vec<NodeId>) {
        let mut handlers = Vec::new();
        let mut found = self.direct(tree, node);
        let mut passed = Vec::new();
        while let Some(at) = found.iter().position(|&guard| self.graph.nodes[guard as usize].kind.is_hidden()) {
            let passage = found.swap_remove(at);
            if passed.contains(&passage) {
                continue;
            }
            passed.push(passage);
            if let Some(guarded) = self.graph.tries.iter().find(|guarded| guarded.entry == passage)
                && !guarded.body.contains(&node)
            {
                handlers.extend(guarded.handlers.iter().copied().filter(|&handler| handler != node));
            }
            let untaken = self.graph.nodes[passage as usize].kind == NodeKind::Untaken;
            for guard in self.direct(tree, passage) {
                // The guard before this one has the guards before it in turn.
                let earlier = untaken && self.graph.nodes[guard as usize].kind == NodeKind::Untaken;
                if guard != node && !earlier && !found.contains(&guard) {
                    found.push(guard);
                }
            }
        }
        (found, handlers)
    }

    pub fn guards(&self, node: NodeId) -> Vec<Guard> {
        let (nested, caught) = self.conditions(&self.nested, node);
        let (real, caught_early) = self.conditions(&self.real, node);
        let mut exits: Vec<Guard> = Vec::new();
        for node in real.into_iter().chain(caught).chain(caught_early) {
            let guard = Guard { node, early_exit: true };
            if !nested.contains(&node) && !exits.contains(&guard) {
                exits.push(guard);
            }
        }
        nested.into_iter().map(|node| Guard { node, early_exit: false }).chain(exits).collect()
    }

    /// The steps inside the branches of a condition or arm.
    pub fn guarded(&self, condition: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut open = vec![condition];
        let mut passed = vec![condition];
        while let Some(current) = open.pop() {
            let first = self.into_arms.partition_point(|&(arm, _)| arm < current);
            let chosen = self.into_arms[first..].iter().take_while(|&&(arm, _)| arm == current);
            let edges = chosen.map(|&(arm, from)| (from, arm)).chain(self.nested.branches_of(current).iter().copied());
            for (from, to) in edges {
                for node in self.nested.decided(from, to) {
                    if self.named(from, to, node) != current || node == current {
                        continue;
                    }
                    found.push(node);
                    if self.graph.nodes[node as usize].kind.is_hidden() && !passed.contains(&node) {
                        passed.push(node);
                        open.push(node);
                    }
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// Code after the condition runs only when none of its branches left the function.
    pub fn exits_early(&self, condition: NodeId) -> bool {
        let inside = |node| {
            self.nested.branches_of(condition).iter()
                .any(|&(own, next)| self.nested.dominated(next, node) && !self.nested.dominated(own, node))
        };
        self.real.branches_of(condition).iter()
            .any(|&(from, to)| self.real.decided(from, to).any(|node| node != condition && !inside(node)))
    }
}

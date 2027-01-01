//! The control shapes that the supported languages share: branches, loops, matches, handlers
//! and nested functions.

use std::collections::HashMap;
use std::ops::Range;

use super::builder::Builder;
use super::jumps::Frame;
use super::jumps::Jump;
use super::builder::NestedFunction;
use super::jumps::Path;
use super::builder::Value;
use super::graph::EdgeKind;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::Try;
use super::graph::Use;
use super::graph::VarId;

/// Emit a condition. The current path goes on as true; the returned one is false.
pub(super) fn test(b: &mut Builder<'_>, uses: Vec<Use>) -> Vec<Path> {
    b.emit(NodeKind::Condition, uses, Vec::new());
    b.current.clone()
}

pub(super) struct Loop<'s> {
    pub label: Option<&'s str>,
    pub result: Option<VarId>,
    /// The body runs before the first test.
    pub tests_last: bool,
}

/// `test` leaves the current path inside the loop and returns the paths out of it.
/// `update` runs between two rounds, `otherwise` when the loop ends without a `break`.
pub(super) fn repeat<'s>(
    b: &mut Builder<'s>,
    shape: &Loop<'s>,
    mut test: impl FnMut(&mut Builder<'s>) -> Vec<Path>,
    body: impl FnOnce(&mut Builder<'s>),
    update: impl FnOnce(&mut Builder<'s>),
    otherwise: impl FnOnce(&mut Builder<'s>),
) {
    let head = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    let mut exits = if shape.tests_last { Vec::new() } else { test(b) };
    b.frames.push(Frame::Breakable {
        label: shape.label,
        plain: true,
        repeats: true,
        result: shape.result,
        breaks: Vec::new(),
        continues: Vec::new(),
    });
    body(b);
    let mut ends = Vec::new();
    if let Some(Frame::Breakable { breaks, continues, .. }) = b.frames.pop() {
        ends = breaks;
        b.current.extend(continues);
    }
    update(b);
    if shape.tests_last {
        exits = test(b);
    }
    back_to(b, head);
    b.current = exits;
    otherwise(b);
    b.current.extend(ends);
}

/// The paths out of a loop that has no condition.
pub(super) fn endless(b: &Builder<'_>) -> Vec<Path> {
    vec![(b.last_node(), EdgeKind::Endless)]
}

fn back_to(b: &mut Builder<'_>, head: NodeId) {
    for (from, kind) in std::mem::take(&mut b.current) {
        b.graph.edges.push((from, head, kind));
    }
}

/// A statement that a `break` can leave. Without `plain`, only one that names `label` does.
pub(super) fn breakable<'s>(
    b: &mut Builder<'s>,
    label: Option<&'s str>,
    plain: bool,
    result: Option<VarId>,
    body: impl FnOnce(&mut Builder<'s>),
) {
    b.frames.push(Frame::Breakable {
        label,
        plain,
        repeats: false,
        result,
        breaks: Vec::new(),
        continues: Vec::new(),
    });
    body(b);
    if let Some(Frame::Breakable { breaks, .. }) = b.frames.pop() {
        b.current.extend(breaks);
    }
}

/// One of several arms runs, chosen by a value and by guards.
pub(super) struct Choice {
    head: NodeId,
    /// Where an arm goes on when its guard is false.
    failed: Vec<Path>,
    ends: Vec<Path>,
}

impl Choice {
    /// Emit the step that chooses.
    pub fn new(b: &mut Builder<'_>, uses: Vec<Use>) -> Self {
        let head = b.emit(NodeKind::Condition, uses, Vec::new());
        Self { head, failed: Vec::new(), ends: Vec::new() }
    }

    /// Start an arm with the step that shows its pattern.
    pub fn arm(&mut self, b: &mut Builder<'_>, uses: Vec<Use>) {
        b.current = vec![(self.head, EdgeKind::Normal)];
        b.current.extend(self.failed.iter().copied());
        b.emit(NodeKind::Arm, uses, Vec::new());
    }

    /// The guard of the current arm can be false on these paths.
    pub fn guard_failed(&mut self, b: &mut Builder<'_>, paths: Vec<Path>) {
        let inside = std::mem::replace(&mut b.current, paths);
        b.current.append(&mut self.failed);
        b.emit(NodeKind::Untaken, Vec::new(), Vec::new());
        self.failed = std::mem::replace(&mut b.current, inside);
    }

    /// The current arm leaves the choice here.
    pub fn end_arm(&mut self, b: &mut Builder<'_>) {
        self.ends.append(&mut b.current);
    }

    /// `exhaustive` when some arm always runs.
    pub fn finish(mut self, b: &mut Builder<'_>, exhaustive: bool) {
        b.current.append(&mut self.ends);
        b.current.append(&mut self.failed);
        if !exhaustive {
            b.current.push((self.head, EdgeKind::Normal));
        }
    }
}

/// Analyse a closure, a nested function or an async block where it is written.
/// `body` must hand its value to `Builder::leave_with`.
pub(super) fn nested_function<'s>(
    b: &mut Builder<'s>,
    runs_once: bool,
    parameters: usize,
    body: impl FnOnce(&mut Builder<'s>, &[VarId]),
) -> Value {
    let result = b.temporary();
    let parameters: Vec<VarId> = (0..parameters).map(|_| b.temporary()).collect();
    let function = b.functions.len() as u32;
    let entry = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    b.functions.push(NestedFunction { parameters: parameters.clone(), steps: entry..entry });
    b.graph.places.vars[result as usize].function = Some(function);
    b.frames.push(Frame::Nested { result, returns: Vec::new() });
    b.scopes.push(HashMap::new());
    b.nesting += 1;
    let lines = b.lines;
    body(b, &parameters);
    b.lines = lines;
    b.nesting -= 1;
    b.scopes.pop();
    if let Some(Frame::Nested { returns, .. }) = b.frames.pop() {
        b.current.extend(returns);
    }
    let end = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    b.functions[function as usize].steps.end = end + 1;
    if runs_once {
        b.current = vec![(end, EdgeKind::Normal), (entry, EdgeKind::Normal)];
    } else {
        b.graph.edges.push((end, entry, EdgeKind::Normal));
        b.current = vec![(entry, EdgeKind::Normal)];
    }
    Value { place: None, ..b.result(result) }
}

/// The body of a `try`, and what its handlers need to know about it.
pub(super) struct Guarded {
    /// Receives the explicitly thrown errors.
    pub error: VarId,
    /// The steps of the body, any of which may throw.
    pub body: Range<NodeId>,
    /// The paths into each handler.
    entries: Vec<Path>,
    /// Position in `Graph::tries`.
    index: usize,
}

pub(super) fn guarded<'s>(b: &mut Builder<'s>, body: impl FnOnce(&mut Builder<'s>)) -> Guarded {
    let error = b.temporary();
    let before = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    b.frames.push(Frame::Try { error, raised: Vec::new() });
    body(b);
    let steps = before + 1..b.last_node() + 1;
    b.graph.tries.push(Try { entry: before, body: steps.clone(), handlers: Vec::new() });
    let mut entries = vec![(before, EdgeKind::Normal)];
    if let Some(Frame::Try { raised, .. }) = b.frames.pop() {
        entries.extend(raised);
    }
    entries.extend(steps.clone().map(|node| (node, EdgeKind::Raise)));
    Guarded { error, body: steps, entries, index: b.graph.tries.len() - 1 }
}

impl Guarded {
    /// Start a handler with the step that shows its header.
    pub fn handler(&self, b: &mut Builder<'_>) -> Value {
        b.current.clone_from(&self.entries);
        let caught = b.result(self.error);
        let node = b.emit(NodeKind::Arm, caught.uses.clone(), Vec::new());
        b.graph.tries[self.index].handlers.push(node);
        b.graph.nodes[node as usize].thrown_in = Some(self.body.clone());
        caught
    }
}

/// Run `body`, then `last` on every way out of it.
pub(super) fn with_finally<'s>(
    b: &mut Builder<'s>,
    body: impl FnOnce(&mut Builder<'s>),
    last: impl FnOnce(&mut Builder<'s>),
) {
    let before = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    b.frames.push(Frame::Finally { entries: Vec::new(), pending: Vec::new() });
    body(b);
    let normal = b.reachable();
    let mut jumps: Vec<Jump> = Vec::new();
    if let Some(Frame::Finally { entries, pending }) = b.frames.pop() {
        b.current.extend(entries);
        jumps = pending;
    }
    b.current.extend((before + 1..b.last_node() + 1).map(|node| (node, EdgeKind::Raise)));
    b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    last(b);
    if jumps.is_empty() || !b.reachable() {
        return;
    }
    let end = b.emit(NodeKind::Passage, Vec::new(), Vec::new());
    for jump in jumps {
        b.current = vec![(end, EdgeKind::Normal)];
        b.jump(jump);
    }
    b.current = vec![(end, if normal { EdgeKind::Normal } else { EdgeKind::Resume })];
}

//! Routes returns, throws and breaks to where they go, through every `finally` on the way.

use super::builder::Builder;
use super::builder::Value;
use super::graph::EdgeKind;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::VarId;

/// Where control goes next from a node, and how.
pub(super) type Path = (NodeId, EdgeKind);

/// Real control flow, not one of the edges that only complete the graph.
pub(super) fn is_taken(kind: EdgeKind) -> bool {
    !matches!(kind, EdgeKind::Resume | EdgeKind::Endless)
}

pub(super) enum Frame<'s> {
    Breakable {
        label: Option<&'s str>,
        /// A plain `break` stops here; labelled blocks need their label.
        plain: bool,
        /// A loop, not a `switch` or a block.
        repeats: bool,
        result: Option<VarId>,
        breaks: Vec<Path>,
        continues: Vec<Path>,
    },
    /// A nested function or an async block.
    Nested { result: VarId, returns: Vec<Path> },
    Try { error: VarId, raised: Vec<Path> },
    Finally { entries: Vec<Path>, pending: Vec<Jump> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Jump {
    /// Index of the frame.
    Break(usize),
    Continue(usize),
    Return,
    Raise,
}

impl Jump {
    /// The jump goes beyond the frame at `index`.
    fn passes(self, index: usize) -> bool {
        match self {
            Self::Break(target) | Self::Continue(target) => target < index,
            Self::Return | Self::Raise => true,
        }
    }
}

impl Builder<'_> {
    pub fn breakable(&self, label: Option<&str>, repeats: bool) -> Option<usize> {
        for (index, frame) in self.frames.iter().enumerate().rev() {
            match frame {
                Frame::Nested { .. } => return None,
                Frame::Breakable { label: own, plain, repeats: own_repeats, .. } => {
                    let found = match label {
                        Some(label) => *own == Some(label),
                        None => *plain && (!repeats || *own_repeats),
                    };
                    if found {
                        return Some(index);
                    }
                }
                Frame::Try { .. } | Frame::Finally { .. } => {}
            }
        }
        None
    }

    /// The variable that a `break` out of this frame gives its value to.
    pub fn break_result(&self, frame: usize) -> Option<VarId> {
        match self.frames.get(frame) {
            Some(Frame::Breakable { result, .. }) => *result,
            _ => None,
        }
    }

    /// Leave along `jump`, through every `finally` on the way.
    pub fn jump(&mut self, jump: Jump) {
        let mut paths = std::mem::take(&mut self.current);
        if matches!(jump, Jump::Return | Jump::Raise) {
            self.current = paths.iter().map(|&(node, _)| (node, EdgeKind::Resume)).collect();
            paths.retain(|&(_, kind)| is_taken(kind));
            for path in &mut paths {
                path.1 = EdgeKind::Leave;
            }
        }
        for (index, frame) in self.frames.iter_mut().enumerate().rev() {
            match (frame, jump) {
                (Frame::Finally { entries, pending }, _) if jump.passes(index) => {
                    entries.extend(paths);
                    if !pending.contains(&jump) {
                        pending.push(jump);
                    }
                    return;
                }
                (Frame::Breakable { breaks, .. }, Jump::Break(target)) if target == index => {
                    breaks.extend(paths);
                    return;
                }
                (Frame::Breakable { continues, .. }, Jump::Continue(target)) if target == index => {
                    continues.extend(paths);
                    return;
                }
                (Frame::Nested { returns, .. }, Jump::Return | Jump::Raise) => {
                    returns.extend(paths);
                    return;
                }
                (Frame::Try { raised, .. }, Jump::Raise) => {
                    raised.extend(paths);
                    return;
                }
                _ => {}
            }
        }
        self.exits.extend(paths.into_iter().map(|(node, _)| node));
    }

    /// The variable a `return` writes, when it does not leave the analysed function.
    pub fn nested_result(&self) -> Option<VarId> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Nested { result, .. } => Some(*result),
            _ => None,
        })
    }

    /// The variable of the handler that catches an error thrown here.
    pub fn caught_by(&self) -> Option<VarId> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Try { error, .. } => Some(Some(*error)),
            Frame::Nested { .. } => Some(None),
            _ => None,
        })?
    }

    /// A `return`, or a value the function ends with.
    pub fn leave_with(&mut self, value: Value, explicit: bool) {
        match self.nested_result() {
            Some(result) => {
                if self.reachable() {
                    self.yield_to(result, value);
                    if let Some(node) = self.graph.nodes.last_mut() {
                        node.ends_nested = true;
                    }
                }
            }
            None if self.reachable() => {
                self.emit(NodeKind::Return, value.uses, Vec::new());
            }
            None => {}
        }
        if explicit {
            self.jump(Jump::Return);
        }
    }

    /// A `throw`: to the handler around it, or out of the function.
    pub fn throw(&mut self, value: Value) {
        match self.caught_by() {
            Some(error) => self.yield_to(error, value),
            None if self.nested_result().is_some() => self.discard(value),
            None if self.reachable() => {
                self.emit(NodeKind::Return, value.uses, Vec::new());
            }
            None => {}
        }
        self.jump(Jump::Raise);
    }
}

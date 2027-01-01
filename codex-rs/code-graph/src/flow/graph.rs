//! The flow graph of one function: its steps, the edges between them, and the places they read and write.

use std::collections::HashMap;
use std::ops::Range;

use super::Approximation;

pub(super) type NodeId = u32;
pub(super) type VarId = u32;
pub(super) type PlaceId = u32;
pub(super) type CallId = u32;

/// Longer field paths are cut here; the rest of the path counts as part of the last field.
const MAX_FIELD_DEPTH: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VarKind {
    Local,
    /// A parameter, including the receiver.
    Parameter,
    /// The value of an inner expression; never shown.
    Temporary,
    /// Not defined by the function: a captured variable, a global or a constant.
    Outer,
}

pub(super) struct Variable {
    pub name: Box<str>,
    pub kind: VarKind,
    pub root: PlaceId,
    /// How many nested functions are around its declaration.
    pub nesting: u16,
    /// Rust: declared `mut`. Elsewhere always true.
    pub mutable: bool,
    /// Holds something through which another place can be changed.
    pub reference: bool,
    /// Rust: declared as `&T` or `&self`, which promises that the value stays as it is.
    pub shared: bool,
    /// Pairs of (place of this variable, place of another variable that it can change).
    pub aliases: Vec<(PlaceId, PlaceId)>,
    /// The nested function this variable holds.
    pub function: Option<u32>,
    /// Rust: clones in either direction, which may be handles to the same shared value.
    pub clones: Vec<PlaceId>,
}

/// A variable or a field path of one.
struct Place {
    var: VarId,
    parent: Option<PlaceId>,
    depth: u8,
    name: Box<str>,
}

#[derive(Default)]
pub(super) struct Places {
    places: Vec<Place>,
    pub vars: Vec<Variable>,
    fields: HashMap<(PlaceId, Box<str>), PlaceId>,
}

impl Places {
    pub fn add(&mut self, name: &str, kind: VarKind, nesting: u16) -> VarId {
        let var = self.vars.len() as VarId;
        let root = self.places.len() as PlaceId;
        self.places.push(Place { var, parent: None, depth: 0, name: name.into() });
        self.vars.push(Variable {
            name: name.into(), kind, root, nesting,
            mutable: true, reference: false, shared: false, aliases: Vec::new(), function: None, clones: Vec::new(),
        });
        var
    }

    pub fn var(&self, place: PlaceId) -> VarId {
        self.places[place as usize].var
    }

    pub fn variable(&self, place: PlaceId) -> &Variable {
        &self.vars[self.var(place) as usize]
    }

    /// The field, and whether the result names exactly that field.
    pub fn field(&mut self, base: PlaceId, name: &str) -> (PlaceId, bool) {
        let depth = self.places[base as usize].depth;
        if depth >= MAX_FIELD_DEPTH {
            return (base, false);
        }
        if let Some(&place) = self.fields.get(&(base, Box::from(name))) {
            return (place, true);
        }
        let place = self.places.len() as PlaceId;
        self.places.push(Place { var: self.var(base), parent: Some(base), depth: depth + 1, name: name.into() });
        self.fields.insert((base, name.into()), place);
        (place, true)
    }

    /// `outer` is `inner` or a value that contains it.
    pub fn contains(&self, outer: PlaceId, inner: PlaceId) -> bool {
        let depth = self.places[outer as usize].depth;
        let mut place = inner;
        while self.places[place as usize].depth > depth {
            let Some(parent) = self.places[place as usize].parent else { return false };
            place = parent;
        }
        place == outer
    }

    pub fn overlaps(&self, left: PlaceId, right: PlaceId) -> bool {
        left == right || self.contains(left, right) || self.contains(right, left)
    }

    pub fn is_field(&self, place: PlaceId) -> bool {
        self.places[place as usize].depth > 0
    }

    pub fn last_name(&self, place: PlaceId) -> &str {
        &self.places[place as usize].name
    }

    /// The dotted path as written.
    pub fn text(&self, place: PlaceId) -> Box<str> {
        let mut names = vec![self.last_name(place)];
        let mut parent = self.places[place as usize].parent;
        while let Some(place) = parent {
            names.push(self.last_name(place));
            parent = self.places[place as usize].parent;
        }
        let mut text = String::new();
        for name in names.into_iter().rev() {
            if !text.is_empty() && !name.starts_with('[') {
                text.push('.');
            }
            text.push_str(name);
        }
        text.into_boxed_str()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Slot {
    Operand,
    Receiver,
    Argument(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Use {
    pub place: PlaceId,
    pub line: u32,
    pub slot: Slot,
    /// Read by a nested function that may run later, so every write counts.
    pub anytime: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Def {
    pub place: PlaceId,
    pub line: u32,
    /// Replaces the whole value, so earlier writes no longer matter.
    pub strong: bool,
    /// Written by a nested function that may run later, so every read counts.
    pub anytime: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NodeKind {
    Statement,
    /// Chooses between its successors.
    Condition,
    /// The pattern of a match arm or a switch case: it guards its body.
    Arm,
    Return,
    /// The function's own parameter; `None` is the receiver.
    Parameter(Option<u16>),
    /// Joins or splits paths without deciding anything a reader would call a condition.
    Passage,
    /// Joins the paths on which the guards of earlier match arms were false.
    Untaken,
}

impl NodeKind {
    /// Only completes the graph; nothing in the source to show.
    pub fn is_hidden(self) -> bool {
        matches!(self, Self::Passage | Self::Untaken)
    }
}

pub(super) struct FlowNode {
    pub kind: NodeKind,
    pub line: u32,
    pub end_line: u32,
    pub uses: Vec<Use>,
    pub defs: Vec<Def>,
    pub call: Option<CallId>,
    /// A caught error: any call among these nodes may have thrown it.
    pub thrown_in: Option<Range<NodeId>>,
    /// One part of a statement that another step completes.
    pub part: bool,
    /// Ends a nested function with its value.
    pub ends_nested: bool,
    pub assumed: Assumptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EdgeKind {
    Normal,
    /// A return or a throw that skips the code after it.
    Leave,
    /// Where control would go if the return or throw before it had not left.
    Resume,
    /// A call in a `try` body that may throw.
    Raise,
    /// The exit that an endless loop never takes, so that it still has one.
    Endless,
}

/// A `try` with handlers.
pub(super) struct Try {
    /// Goes on to the body, or to a handler.
    pub entry: NodeId,
    pub body: Range<NodeId>,
    pub handlers: Vec<NodeId>,
}

/// A place that a call may change.
#[derive(Clone, Copy, Debug)]
pub(super) struct Write {
    /// The receiver or argument through which it does.
    pub slot: Slot,
    pub place: PlaceId,
    /// The source says so, as in `&mut place` or `place.method()`.
    pub explicit: bool,
}

pub(super) struct Call {
    pub node: NodeId,
    pub name: Box<str>,
    pub qualifier: Option<Box<str>>,
    pub line: u32,
    pub column: u32,
    pub arguments: u16,
    /// Keyword arguments by written position.
    pub keywords: Vec<(u16, Box<str>)>,
    pub writes: Vec<Write>,
    /// A language construct such as `format!`, not a function of the project.
    pub builtin: bool,
}

#[derive(Default)]
pub(super) struct Graph {
    pub nodes: Vec<FlowNode>,
    pub edges: Vec<(NodeId, NodeId, EdgeKind)>,
    pub places: Places,
    pub calls: Vec<Call>,
    /// Nodes that a `?` follows, with its line.
    pub error_exits: Vec<(NodeId, u32)>,
    pub tries: Vec<Try>,
    /// The steps of each nested function, in the order they start.
    pub nested: Vec<Range<NodeId>>,
    /// Variables that some call was taken to leave unchanged.
    pub unchanged: Vec<(VarId, Approximation)>,
    pub exit: NodeId,
    pub assumed: Assumptions,
}

/// A set of approximations.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Assumptions(u16);

const APPROXIMATIONS: [Approximation; 13] = [
    Approximation::MethodMayMutateReceiver,
    Approximation::ImmutableBindingAssumedUnchanged,
    Approximation::ArgumentsAssumedUnchanged,
    Approximation::CallMayMutateArgument,
    Approximation::AliasesFollowedByName,
    Approximation::NestedFunctionRunsAtAnyTime,
    Approximation::ErrorExitsNotFollowed,
    Approximation::EarlyExitConditionsNotExpanded,
    Approximation::CodeAfterEarlyExitNotListed,
    Approximation::AnyCallInTryMayThrow,
    Approximation::MacroArgumentsTakenAsRead,
    Approximation::DeepNestingReadAsNames,
    Approximation::SyntaxErrorInFunction,
];

impl Assumptions {
    pub fn add(&mut self, approximation: Approximation) {
        self.0 |= 1 << approximation as u16;
    }

    pub fn has(self, approximation: Approximation) -> bool {
        self.0 & (1 << approximation as u16) != 0
    }

    pub fn merge(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub fn list(self) -> Vec<Approximation> {
        APPROXIMATIONS.into_iter().filter(|&item| self.has(item)).collect()
    }
}

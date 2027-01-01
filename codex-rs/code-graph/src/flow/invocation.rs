//! Emits the step of a call: what it receives, what it may write and what its result lends.

use tree_sitter::Node;

use super::Approximation;
use super::builder::Builder;
use super::builder::Value;
use super::graph::Call;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::VarKind;
use super::graph::Write;
use super::methods::MethodEffect;
use super::syntax::column;
use super::syntax::line;

pub(super) struct Invocation<'t> {
    /// The last segment of the called name; `None` for the result of an expression.
    pub name: Option<Node<'t>>,
    pub call: Node<'t>,
    pub argument_list: Option<Node<'t>>,
    pub qualifier: Option<Box<str>>,
    pub receiver: Option<Value>,
    /// What decides which function runs.
    pub callee: Value,
    pub arguments: Vec<Value>,
    pub keywords: Vec<(u16, Box<str>)>,
    pub writes: Vec<Write>,
    /// The place that the result is a clone of.
    pub clone_of: Option<PlaceId>,
    /// Places that change when the result's content is changed.
    pub lends: Vec<PlaceId>,
    pub builtin: bool,
    pub assumed: Option<Approximation>,
    /// Places that the call might change but is taken not to.
    pub unchanged: Vec<(PlaceId, Approximation)>,
}

impl<'t> Invocation<'t> {
    pub fn new(call: Node<'t>) -> Self {
        Self {
            name: None,
            call,
            argument_list: None,
            qualifier: None,
            receiver: None,
            callee: Value::default(),
            arguments: Vec::new(),
            keywords: Vec::new(),
            writes: Vec::new(),
            clone_of: None,
            lends: Vec::new(),
            builtin: false,
            assumed: None,
            unchanged: Vec::new(),
        }
    }

    /// Decide what calling a method does to its receiver.
    pub fn affect_receiver(&mut self, b: &Builder<'_>, effect: MethodEffect) {
        let Some(receiver) = &self.receiver else { return };
        match effect {
            MethodEffect::Reads => {}
            MethodEffect::Passes => self.lends.extend(&receiver.borrows),
            MethodEffect::Lends => {
                self.lends.extend(receiver.place.iter().chain(&receiver.borrows));
            }
            MethodEffect::Writes | MethodEffect::Unknown => {
                let places = match receiver.place {
                    Some(place) => vec![place],
                    None => receiver.borrows.clone(),
                };
                self.lends.extend(&receiver.borrows);
                let may_change = effect == MethodEffect::Writes || receiver.place.is_none_or(|place| {
                    let variable = b.graph.places.variable(place);
                    variable.mutable || variable.reference
                });
                if may_change {
                    if effect == MethodEffect::Unknown && !places.is_empty() {
                        self.assumed = Some(Approximation::MethodMayMutateReceiver);
                    }
                    self.writes.extend(places.into_iter().map(|place| Write { slot: Slot::Receiver, place, explicit: true }));
                } else {
                    let open = places.into_iter().filter(|&place| !b.graph.places.variable(place).shared);
                    self.unchanged.extend(open.map(|place| (place, Approximation::ImmutableBindingAssumedUnchanged)));
                }
            }
        }
    }

    /// Arguments that lend a place may be written through. `explicit` tells which ones say `&mut`.
    pub fn write_through_arguments(&mut self, explicit: impl Fn(usize) -> bool) {
        for (index, argument) in self.arguments.iter().enumerate() {
            for &place in &argument.borrows {
                let explicit = explicit(index);
                self.writes.push(Write { slot: Slot::Argument(index as u16), place, explicit });
                self.lends.push(place);
                if !explicit {
                    self.assumed = self.assumed.or(Some(Approximation::CallMayMutateArgument));
                }
            }
        }
    }

    /// Locks, cells and atomics change the value that every handle to it shares.
    pub fn reach_clones(&mut self, b: &Builder<'_>) {
        let Some(place) = self.receiver.as_ref().and_then(|receiver| receiver.place) else { return };
        let clones = b.graph.places.variable(place).clones.clone();
        if !self.writes.is_empty() {
            self.writes.extend(clones.iter().map(|&place| Write { slot: Slot::Receiver, place, explicit: false }));
        }
        self.lends.extend(clones);
    }

    /// JavaScript and Python objects are shared, so a call made only for its effect may
    /// change them. `keeps` when the function is known not to.
    pub fn affect_shared_arguments(&mut self, b: &Builder<'_>, for_effect: bool, keeps: bool) {
        let lent: Vec<(Slot, PlaceId)> = self.arguments.iter().enumerate()
            .flat_map(|(index, argument)| argument.borrows.iter().map(move |&place| (Slot::Argument(index as u16), place)))
            .filter(|&(_, place)| b.graph.places.variable(place).kind != VarKind::Outer)
            .collect();
        if lent.is_empty() || keeps {
            return;
        }
        if for_effect {
            self.writes.extend(lent.into_iter().map(|(slot, place)| Write { slot, place, explicit: false }));
            self.assumed = Some(Approximation::CallMayMutateArgument);
        } else {
            self.unchanged.extend(lent.into_iter().map(|(_, place)| (place, Approximation::ArgumentsAssumedUnchanged)));
        }
    }

    pub fn emit(self, b: &mut Builder<'_>) -> Value {
        for (place, approximation) in &self.unchanged {
            let var = b.graph.places.var(*place);
            b.graph.unchanged.push((var, *approximation));
        }
        let lines = self.name.map_or(b.lines, |name| b.call_lines(name, self.call, self.argument_list));
        let at = self.name.map_or(lines.start, line);
        let count = self.arguments.len() as u16;
        let mut uses = self.receiver.map(|receiver| receiver.with_slot(Slot::Receiver)).unwrap_or_default();
        uses.extend(self.callee.uses);
        for (index, argument) in self.arguments.into_iter().enumerate() {
            uses.extend(argument.with_slot(Slot::Argument(index as u16)));
        }
        let result = b.temporary();
        let mut lent = Value::default();
        for place in self.lends {
            if !lent.borrows.contains(&place) {
                lent.borrows.push(place);
            }
        }
        let mut defs = Vec::new();
        for write in &self.writes {
            b.change(write.place, at, &mut defs);
        }
        let aliased = defs.iter().any(|def| !self.writes.iter().any(|write| write.place == def.place));
        defs.push(b.bind(result, &lent, at));
        let node = b.emit_at(lines, NodeKind::Statement, uses, defs);
        if aliased {
            b.assume(Approximation::AliasesFollowedByName);
        }
        if let Some(assumed) = self.assumed {
            b.assume(assumed);
        }
        if let Some(name) = self.name
            && !b.stopped()
        {
            b.graph.nodes[node as usize].call = Some(b.graph.calls.len() as u32);
            b.graph.calls.push(Call {
                node,
                name: b.text(name).into(),
                qualifier: self.qualifier,
                line: line(name),
                column: column(name),
                arguments: count,
                keywords: self.keywords,
                writes: self.writes,
                builtin: self.builtin,
            });
        }
        Value { borrows: lent.borrows, place: None, clone_of: self.clone_of, ..b.read(b.root(result), at) }
    }
}

/// Evaluate arguments in order, each on its own lines when the statement is long.
pub(super) fn arguments<'s>(
    b: &mut Builder<'s>,
    nodes: &[Node<'_>],
    receiver: Option<&mut Value>,
    is_function: fn(&str) -> bool,
    mut read: impl FnMut(&mut Builder<'s>, Node<'_>) -> Value,
) -> Vec<Value> {
    let mut receiver = receiver;
    let mut values: Vec<Value> = Vec::with_capacity(nodes.len());
    for &node in nodes {
        for earlier in receiver.iter_mut().map(|value| &mut **value).chain(&mut values) {
            b.settle(earlier, node);
        }
        // A nested function in argument position is fed by whatever the call works on.
        b.feed = is_function(node.kind()).then(|| {
            let mut feed = Value::default();
            for earlier in receiver.iter().map(|value| &**value).chain(&values) {
                feed.join(earlier.clone());
            }
            feed
        });
        let value = read(b, node);
        b.feed = None;
        values.push(b.part(value, node));
    }
    values
}

/// Remember which step produced each argument of a call to a local variable.
pub(super) fn late_arguments(b: &mut Builder<'_>, callee: u32, first: usize, arguments: &[Value]) {
    for (index, argument) in arguments.iter().enumerate() {
        let Some(read) = argument.uses.first() else { continue };
        if b.graph.places.variable(read.place).kind != VarKind::Temporary {
            continue;
        }
        let node = (first..b.graph.nodes.len()).rev()
            .find(|&node| b.graph.nodes[node].defs.iter().any(|def| def.place == read.place));
        if let Some(node) = node {
            b.late_argument(callee, index, node as u32, read.line);
        }
    }
}

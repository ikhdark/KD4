//! Turns the reached steps into the lines, calls and names that the caller sees.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::Access;
use super::Approximation;
use super::CallRole;
use super::Direction;
use super::OuterName;
use super::ReachedCall;
use super::ReachedParameter;
use super::Request;
use super::Role;
use super::STEP_TEXT_BYTES;
use super::Slice;
use super::Step;
use super::aliases;
use super::graph::Call;
use super::graph::FlowNode;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::VarKind;
use super::graph::Write;
use super::locate::Function;
use super::slice::Flow;
use super::slice::Reach;
use super::slice::Reached;
use super::slice::Seeds;

/// A step under construction; several nodes can share its line.
struct Draft {
    end_line: u32,
    role: Role,
    variables: Vec<Box<str>>,
    from: BTreeSet<u32>,
    guarded_by: BTreeSet<u32>,
}

pub(super) fn assemble(
    request: &Request<'_>, function: &Function<'_>, flow: &mut Flow<'_>, seeds: &Seeds, reached: &Reached,
) -> Slice {
    let graph = flow.graph;
    let shown: Vec<NodeId> = (0..graph.nodes.len() as NodeId)
        .filter(|&node| is_visible(graph, reached, node as usize))
        .collect();
    let lines = source_lines(request.source, function);
    let steps = steps(flow, reached, &shown, &lines, function.start_line);
    let mut covered = 0;
    let mut last = 0;
    for step in &steps {
        covered += (step.end_line + 1).saturating_sub(step.line.max(last + 1));
        last = last.max(step.end_line);
    }
    let error_exits = error_exits(flow, seeds, reached, request.direction);
    let mut assumed = graph.assumed;
    assumed.merge(reached.assumed);
    if !error_exits.is_empty() {
        assumed.add(Approximation::ErrorExitsNotFollowed);
    }
    let followed: std::collections::HashSet<u32> = shown.iter().flat_map(|&node| {
        let read = reached.uses[node as usize].iter().map(move |&(index, _)| graph.nodes[node as usize].uses[index].place);
        read.chain(reached.written[node as usize].iter().copied()).map(|place| graph.places.var(place))
    }).collect();
    for &(_, approximation) in graph.unchanged.iter().filter(|(var, _)| followed.contains(var)) {
        assumed.add(approximation);
    }
    let anytime = shown.iter().any(|&node| {
        let node = &graph.nodes[node as usize];
        node.uses.iter().any(|read| read.anytime) || node.defs.iter().any(|def| def.anytime)
    });
    if anytime {
        assumed.add(Approximation::NestedFunctionRunsAtAnyTime);
    }
    let returns = |wanted: Reach| {
        request.direction == Direction::Forward
            && shown.iter().any(|&node| {
                graph.nodes[node as usize].kind == NodeKind::Return && reached.reach[node as usize] == wanted
            })
    };
    let returned = returns(Reach::Value);
    let returned_via_condition = !returned && returns(Reach::Condition);
    Slice {
        function: function.name.clone(),
        start_line: function.start_line,
        end_line: function.end_line,
        seed: seeds.names.clone(),
        steps,
        parameters: match request.direction {
            Direction::Backward => parameters(graph, reached, &shown),
            Direction::Forward => Vec::new(),
        },
        calls: match request.direction {
            Direction::Backward => supplying_calls(graph, reached, &shown),
            Direction::Forward => receiving_calls(graph, reached, &shown),
        },
        returned: returned || returned_via_condition,
        returned_via_condition,
        outer: outer_names(graph, reached, &shown, request.direction),
        error_exits,
        lines_total: function.end_line - function.start_line + 1,
        lines_in_slice: covered,
        approximations: assumed.list(),
    }
}

fn source_lines<'s>(source: &'s str, function: &Function<'_>) -> Vec<&'s str> {
    let start = function.node.start_byte() - function.node.start_position().column.min(function.node.start_byte());
    source.get(start..).unwrap_or_default().split('\n')
        .take((function.end_line - function.start_line + 1) as usize).collect()
}

/// A part of a statement says nothing about a condition that decides the whole statement.
fn is_visible(graph: &Graph, reached: &Reached, id: usize) -> bool {
    let node = &graph.nodes[id];
    let only_decided = reached.reach[id] == Reach::Condition && reached.uses[id].is_empty();
    reached.reach[id] != Reach::None && !node.kind.is_hidden() && !(node.part && only_decided)
}

fn is_named(graph: &Graph, place: PlaceId) -> bool {
    graph.places.variable(place).kind != VarKind::Temporary
}

fn role(graph: &Graph, node: &FlowNode, written: &[PlaceId]) -> Role {
    match node.kind {
        NodeKind::Parameter(_) => Role::Parameter,
        NodeKind::Return => Role::Returns,
        NodeKind::Condition | NodeKind::Arm => Role::Condition,
        NodeKind::Statement if node.ends_nested => Role::Returns,
        NodeKind::Statement | NodeKind::Passage | NodeKind::Untaken => {
            let mut role = Role::Uses;
            for def in node.defs.iter().filter(|def| is_named(graph, def.place) && written.contains(&def.place)) {
                role = role.min(if def.strong { Role::Defines } else { Role::Mutates });
            }
            role
        }
    }
}

fn steps(flow: &mut Flow<'_>, reached: &Reached, shown: &[NodeId], lines: &[&str], start_line: u32) -> Vec<Step> {
    let graph = flow.graph;
    let mut drafts: BTreeMap<u32, Draft> = BTreeMap::new();
    let is_shown = |node: NodeId| reached.reach[node as usize] != Reach::None;
    for &id in shown {
        let node = &graph.nodes[id as usize];
        let written = &reached.written[id as usize];
        let draft = drafts.entry(node.line).or_insert_with(|| Draft {
            end_line: node.end_line,
            role: Role::Uses,
            variables: Vec::new(),
            from: BTreeSet::new(),
            guarded_by: BTreeSet::new(),
        });
        draft.end_line = draft.end_line.max(node.end_line);
        draft.role = draft.role.min(role(graph, node, written));
        let followed = &reached.uses[id as usize];
        // A condition that is only shown still tells what it tests.
        let whole = reached.reach[id as usize] == Reach::Shown && followed.is_empty();
        let read = node.uses.iter().enumerate()
            .filter(|(index, _)| whole || followed.iter().any(|(own, _)| own == index))
            .map(|(_, read)| read.place);
        for place in written.iter().copied().chain(read).filter(|&place| is_named(graph, place)) {
            let name = graph.places.text(place);
            if !draft.variables.contains(&name) {
                draft.variables.push(name);
            }
        }
        for guard in flow.guards(id).iter() {
            let line = graph.nodes[guard.node as usize].line;
            if is_shown(guard.node) && line != node.line {
                draft.guarded_by.insert(line);
            }
        }
    }
    for &(reader, writer) in &reached.links {
        let (to, from) = (graph.nodes[reader as usize].line, graph.nodes[writer as usize].line);
        if to != from
            && is_shown(writer)
            && let Some(draft) = drafts.get_mut(&to)
        {
            draft.from.insert(from);
        }
    }
    drafts.into_iter()
        .map(|(line, draft)| {
            let first = (line - start_line.min(line)) as usize;
            let last = (draft.end_line - start_line.min(draft.end_line)) as usize;
            let text = lines.get(first..=last).unwrap_or_default().join(" ");
            Step {
                line,
                end_line: draft.end_line,
                text: crate::facts::one_line(&text, STEP_TEXT_BYTES),
                role: draft.role,
                variables: draft.variables,
                from: draft.from.into_iter().collect(),
                guarded_by: draft.guarded_by.into_iter().collect(),
            }
        })
        .collect()
}

fn parameters(graph: &Graph, reached: &Reached, shown: &[NodeId]) -> Vec<ReachedParameter> {
    let mut found: BTreeMap<(Option<u16>, Box<str>), bool> = BTreeMap::new();
    for &id in shown {
        let NodeKind::Parameter(index) = graph.nodes[id as usize].kind else { continue };
        for &place in reached.written[id as usize].iter().filter(|&&place| is_named(graph, place)) {
            let via_condition = reached.reach[id as usize] != Reach::Value;
            found.entry((index, graph.places.text(place)))
                .and_modify(|known| *known &= via_condition).or_insert(via_condition);
        }
    }
    found.into_iter().map(|((index, name), via_condition)| ReachedParameter { index, name, via_condition }).collect()
}

fn reached_call(call: &Call, role: CallRole, slot: Slot, via_condition: bool) -> ReachedCall {
    let argument = match slot {
        Slot::Argument(index) => Some(index),
        Slot::Receiver | Slot::Operand => None,
    };
    let keyword = argument.and_then(|index| call.keywords.iter().find(|(own, _)| *own == index));
    ReachedCall {
        line: call.line,
        column: call.column,
        role,
        argument,
        keyword: keyword.map(|(_, name)| name.clone()),
        name: call.name.clone(),
        qualifier: call.qualifier.clone(),
        via_condition,
    }
}

fn project_calls<'g>(graph: &'g Graph, shown: &[NodeId]) -> impl Iterator<Item = (usize, &'g Call)> {
    shown.iter().filter_map(|&id| {
        let call = &graph.calls[graph.nodes[id as usize].call? as usize];
        (!call.builtin).then_some((id as usize, call))
    })
}

fn supplying_calls(graph: &Graph, reached: &Reached, shown: &[NodeId]) -> Vec<ReachedCall> {
    let mut found = BTreeSet::new();
    for (id, call) in project_calls(graph, shown) {
        let written = &reached.written[id];
        let via_condition = reached.reach[id] != Reach::Value;
        if written.iter().any(|&place| !is_named(graph, place)) {
            found.insert(reached_call(call, CallRole::Result, Slot::Operand, via_condition));
        }
        for &Write { slot, place, .. } in &call.writes {
            let wanted = written.contains(&place)
                || aliases::changed_with(&graph.places, place).iter().any(|other| written.contains(other));
            if wanted {
                found.insert(reached_call(call, CallRole::Argument, slot, via_condition));
            }
        }
    }
    found.into_iter().collect()
}

fn receiving_calls(graph: &Graph, reached: &Reached, shown: &[NodeId]) -> Vec<ReachedCall> {
    let mut found = BTreeSet::new();
    for (id, call) in project_calls(graph, shown) {
        let mut slots: Vec<(Slot, bool)> = Vec::new();
        for &(index, reach) in &reached.uses[id] {
            let Some(read) = graph.nodes[id].uses.get(index) else { continue };
            let via_condition = reach != Reach::Value;
            match slots.iter_mut().find(|(slot, _)| *slot == read.slot) {
                Some((_, known)) => *known &= via_condition,
                None if read.slot != Slot::Operand => slots.push((read.slot, via_condition)),
                None => {}
            }
        }
        found.extend(slots.into_iter().map(|(slot, via)| reached_call(call, CallRole::Argument, slot, via)));
    }
    found.into_iter().collect()
}

fn outer_names(graph: &Graph, reached: &Reached, shown: &[NodeId], direction: Direction) -> Vec<OuterName> {
    let places = &graph.places;
    let receiver = graph.nodes.iter().position(|node| node.kind == NodeKind::Parameter(None));
    let receiver_var = receiver.and_then(|node| graph.nodes[node].defs.first()).map(|def| places.var(def.place));
    let is_receiver_field = |place| places.is_field(place) && Some(places.var(place)) == receiver_var;
    let is_outer = |place| places.variable(place).kind == VarKind::Outer;
    let mut found = BTreeSet::new();
    let mut add = |line, place, access| {
        found.insert(OuterName { line, name: places.text(place), access });
    };
    for &(node, index) in &reached.from_entry {
        if let Some(read) = graph.nodes[node as usize].uses.get(index).filter(|read| is_outer(read.place)) {
            add(read.line, read.place, Access::Read);
        }
    }
    for &id in shown {
        let node = &graph.nodes[id as usize];
        for &(index, _) in &reached.uses[id as usize] {
            let Some(read) = node.uses.get(index) else { continue };
            // A field that the function set itself no longer comes from outside.
            let forward = direction == Direction::Forward;
            let kept = receiver.is_some_and(|receiver| reached.links.binary_search(&(id, receiver as NodeId)).is_ok());
            if is_receiver_field(read.place) && kept || forward && is_outer(read.place) {
                add(read.line, read.place, Access::Read);
            }
        }
        for def in &node.defs {
            let relevant = reached.written[id as usize].contains(&def.place);
            if relevant && (is_receiver_field(def.place) || is_outer(def.place)) {
                add(def.line, def.place, Access::Write);
            }
        }
    }
    found.into_iter().collect()
}

fn error_exits(flow: &Flow<'_>, seeds: &Seeds, reached: &Reached, direction: Direction) -> Vec<u32> {
    let exits = &flow.graph.error_exits;
    if exits.is_empty() {
        return Vec::new();
    }
    let lines: BTreeSet<u32> = match direction {
        Direction::Forward => {
            exits.iter().filter(|&&(node, _)| reached.reach[node as usize] == Reach::Value).map(|&(_, line)| line).collect()
        }
        Direction::Backward => {
            let before = flow.leads_to(seeds.nodes.iter().map(|seed| seed.node).collect(), false);
            exits.iter().filter(|&&(node, _)| before[node as usize]).map(|&(_, line)| line).collect()
        }
    };
    lines.into_iter().collect()
}

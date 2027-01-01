//! Turns what the caller asked about into the steps where the slice starts.

use super::Direction;
use super::FlowError;
use super::Request;
use super::Seed;
use super::graph::Call;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::VarKind;
use super::locate::Function;
use super::slice::Flow;
use super::slice::SeedNode;
use super::slice::Seeds;
use super::slice::slot_uses;

pub(super) fn find(request: &Request<'_>, function: &Function<'_>, flow: &mut Flow<'_>) -> Result<Seeds, FlowError> {
    let graph = flow.graph;
    match request.seed {
        Seed::Line { line, variable } => on_line(flow, line, variable, request.direction),
        Seed::Argument { line, column, index } => {
            let call = call_at(graph, line, column)?;
            if index >= call.arguments {
                return Err(FlowError::NoSuchArgument { line, name: call.name.clone(), index, count: call.arguments });
            }
            let uses = slot_uses(graph, call.node, Slot::Argument(index));
            let mut names = Vec::new();
            for &read in &uses {
                add_names(&mut names, flow.names(call.node, read)?);
            }
            Ok(Seeds { nodes: vec![SeedNode { node: call.node, uses: Some(uses), defs: None }], names })
        }
        Seed::Return => {
            let returns: Vec<NodeId> = (0..graph.nodes.len() as NodeId)
                .filter(|&node| graph.nodes[node as usize].kind == NodeKind::Return)
                .collect();
            if returns.is_empty() {
                return Err(FlowError::NoReturnValue { function: function.name.clone() });
            }
            let mut names = Vec::new();
            for &node in &returns {
                for read in 0..graph.nodes[node as usize].uses.len() {
                    add_names(&mut names, flow.names(node, read)?);
                }
            }
            Ok(Seeds { nodes: returns.into_iter().map(whole).collect(), names })
        }
        Seed::Parameter { index } => {
            let nodes: Vec<SeedNode> = (0..graph.nodes.len() as NodeId)
                .filter(|&node| graph.nodes[node as usize].kind == NodeKind::Parameter(index))
                .map(whole)
                .collect();
            if nodes.is_empty() {
                let count = function.parameters.iter().filter(|(index, _)| index.is_some()).count() as u16;
                return Err(FlowError::NoSuchParameter { index, function: function.name.clone(), count });
            }
            let names = nodes.iter().flat_map(|seed| &graph.nodes[seed.node as usize].defs)
                .map(|def| graph.places.text(def.place)).collect();
            Ok(Seeds { nodes, names })
        }
        Seed::CallResult { line, column } => {
            let call = call_at(graph, line, column)?;
            let result = graph.nodes[call.node as usize].defs.iter().map(|def| def.place)
                .filter(|&place| graph.places.variable(place).kind == VarKind::Temporary).collect();
            Ok(Seeds {
                nodes: vec![SeedNode { node: call.node, uses: Some(Vec::new()), defs: Some(result) }],
                names: vec![format!("{}(..)", call.name).into()],
            })
        }
    }
}

fn whole(node: NodeId) -> SeedNode {
    SeedNode { node, uses: None, defs: None }
}

fn add_names(names: &mut Vec<Box<str>>, more: Vec<Box<str>>) {
    for name in more {
        if !names.contains(&name) {
            names.push(name);
        }
    }
}

fn call_at(graph: &Graph, line: u32, column: u32) -> Result<&Call, FlowError> {
    graph.calls.iter().find(|call| call.line == line && call.column == column).ok_or_else(|| FlowError::NoCallAtPosition {
        line,
        column,
        found: graph.calls.iter().filter(|call| call.line == line)
            .map(|call| format!("{}:{}", call.name, call.column).into()).collect(),
    })
}

/// A variable that one step reads or writes on the seed line.
#[derive(Clone, Copy)]
struct Mention {
    node: NodeId,
    place: PlaceId,
    /// Position in the step's reads; `None` is a write.
    read: Option<usize>,
}

/// Only an assumption about a call says that it writes the variable.
fn only_assumed(graph: &Graph, mention: &Mention) -> bool {
    let Some(call) = graph.nodes[mention.node as usize].call else { return false };
    let mut writes = graph.calls[call as usize].writes.iter().filter(|write| write.place == mention.place).peekable();
    writes.peek().is_some() && writes.all(|write| !write.explicit)
}

fn mentions(graph: &Graph, on_line: impl Fn(&super::graph::FlowNode, u32) -> bool) -> Vec<Mention> {
    let mut found = Vec::new();
    for (id, node) in graph.nodes.iter().enumerate() {
        let id = id as NodeId;
        let named = |place| graph.places.variable(place).kind != VarKind::Temporary;
        for def in node.defs.iter().filter(|def| named(def.place) && on_line(node, def.line)) {
            found.push(Mention { node: id, place: def.place, read: None });
        }
        for (index, read) in node.uses.iter().enumerate().filter(|(_, read)| named(read.place) && on_line(node, read.line)) {
            found.push(Mention { node: id, place: read.place, read: Some(index) });
        }
    }
    found
}

fn on_line(flow: &mut Flow<'_>, line: u32, variable: Option<&str>, direction: Direction) -> Result<Seeds, FlowError> {
    let graph = flow.graph;
    let exact = mentions(graph, |_, at| at == line);
    // A line in the middle of a statement may hold only part of it.
    let around = || mentions(graph, |node, _| node.line <= line && line <= node.end_line);
    let mut chosen = match variable {
        Some(name) => {
            let found = named(graph, &exact, name).or_else(|| named(graph, &around(), name));
            found.ok_or_else(|| FlowError::VariableNotOnLine {
                line,
                variable: Some(name.into()),
                found: texts(graph, &if exact.is_empty() { around() } else { exact }),
            })?
        }
        None if exact.is_empty() => around(),
        None => exact,
    };
    if chosen.is_empty() {
        // A line such as `return false;` has no variable but still has conditions.
        let nodes: Vec<SeedNode> = (0..graph.nodes.len() as NodeId)
            .filter(|&node| {
                let step = &graph.nodes[node as usize];
                !step.kind.is_hidden() && step.line <= line && line <= step.end_line
            })
            .map(whole)
            .collect();
        if nodes.is_empty() {
            return Err(FlowError::VariableNotOnLine { line, variable: None, found: Vec::new() });
        }
        return Ok(Seeds { nodes, names: Vec::new() });
    }
    if variable.is_some() && direction == Direction::Backward {
        // The question is what the call is given, not what it might do to it.
        let all = chosen.clone();
        chosen.retain(|mention| {
            mention.read.is_some()
                || !only_assumed(graph, mention)
                || !all.iter().any(|other| other.node == mention.node && other.place == mention.place && other.read.is_some())
        });
    }
    let writes: Vec<Mention> = chosen.iter().copied().filter(|mention| mention.read.is_none()).collect();
    let reads_count = writes.is_empty() || variable.is_none() && direction == Direction::Backward;
    let names = texts(graph, if reads_count { &chosen } else { &writes });
    let mut nodes: Vec<SeedNode> = Vec::new();
    for mention in &chosen {
        match (mention.read, direction) {
            (None, Direction::Backward) => nodes.push(whole(mention.node)),
            (None, Direction::Forward) => {
                nodes.push(SeedNode { node: mention.node, uses: None, defs: Some(vec![mention.place]) });
            }
            (Some(_), Direction::Backward) if variable.is_none() => nodes.push(whole(mention.node)),
            // The written value already includes what it was written from.
            (Some(_), _) if !writes.is_empty() => {}
            (Some(index), Direction::Backward) => {
                nodes.push(SeedNode { node: mention.node, uses: Some(vec![index]), defs: None });
            }
            (Some(index), Direction::Forward) => {
                nodes.extend(flow.same_value(mention.node, index)?.into_iter()
                    .map(|(node, index)| SeedNode { node, uses: Some(vec![index]), defs: None }));
            }
        }
    }
    Ok(Seeds { nodes, names })
}

/// The mentions of `name`: the exact path, else anything of that variable, else a field of that name.
fn named(graph: &Graph, mentions: &[Mention], name: &str) -> Option<Vec<Mention>> {
    let places = &graph.places;
    let matches: [&dyn Fn(PlaceId) -> bool; 3] = [
        &|place| *places.text(place) == *name,
        &|place| *places.variable(place).name == *name,
        &|place| places.last_name(place) == name,
    ];
    matches.iter().find_map(|matches| {
        let found: Vec<Mention> = mentions.iter().copied().filter(|mention| matches(mention.place)).collect();
        (!found.is_empty()).then_some(found)
    })
}

fn texts(graph: &Graph, mentions: &[Mention]) -> Vec<Box<str>> {
    let mut names = Vec::new();
    add_names(&mut names, mentions.iter().map(|mention| graph.places.text(mention.place)).collect());
    names
}

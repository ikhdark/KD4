//! Builds the flow graph step by step: emits nodes, binds names and routes jumps.

use std::collections::HashMap;
use std::collections::HashSet;

use tree_sitter::Node;

use super::Approximation;
use super::FlowError;
use super::Request;
use super::aliases;
use super::graph::Assumptions;
use super::graph::Def;
use super::graph::EdgeKind;
use super::graph::FlowNode;
use super::graph::Graph;
use super::graph::NodeId;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::Use;
use super::graph::VarId;
use super::graph::VarKind;
use super::javascript;
use super::jumps::Frame;
use super::jumps::Path;
use super::jumps::is_taken;
use super::locate::Function;
use super::python;
use super::rust;
use super::syntax;
use super::syntax::Layout;
use super::syntax::Lines;

const MAX_NODES: usize = 20_000;
/// Deeper expressions are read for their names only, which bounds the stack.
const MAX_DEPTH: u16 = 96;

/// What an expression reads, before the step that consumes it exists.
#[derive(Clone, Default)]
pub(super) struct Value {
    pub uses: Vec<Use>,
    /// Places that change when the content of this value is changed.
    pub borrows: Vec<PlaceId>,
    /// The place this value is, when it is nothing more than one.
    pub place: Option<PlaceId>,
    /// `place` is one element of the named place, not all of it.
    pub partial: bool,
    /// The nested function this value is.
    pub function: Option<u32>,
    /// The place this value is a clone of.
    pub clone_of: Option<PlaceId>,
    /// A new object's fields, with the places they share.
    pub members: Vec<(Box<str>, PlaceId)>,
}

impl Value {
    /// Both values feed the same result.
    pub fn join(&mut self, other: Self) {
        self.uses.extend(other.uses);
        for place in other.borrows {
            if !self.borrows.contains(&place) {
                self.borrows.push(place);
            }
        }
        self.place = None;
        self.members.clear();
        self.clone_of = None;
        self.function = self.function.or(other.function);
    }

    pub fn with_slot(mut self, slot: Slot) -> Vec<Use> {
        for read in &mut self.uses {
            read.slot = slot;
        }
        self.uses
    }

    /// Only what was read, not what it is or can change.
    pub fn read_only(mut self) -> Self {
        self.borrows.clear();
        self.members.clear();
        self.clone_of = None;
        self.place = None;
        self.function = None;
        self
    }
}

/// What happens with the value of an expression or a block.
#[derive(Clone, Copy, Debug)]
pub(super) enum Sink {
    Discard,
    Store(VarId),
    /// The function or nested function ends with it.
    Leave,
}

/// A nested function whose parameters get values at its call sites.
pub(super) struct NestedFunction {
    pub parameters: Vec<VarId>,
    pub steps: std::ops::Range<NodeId>,
}

/// An argument given to a variable that may turn out to hold a nested function.
struct LateArgument {
    callee: VarId,
    index: usize,
    node: NodeId,
    line: u32,
}

pub(super) struct Builder<'s> {
    pub source: &'s str,
    pub graph: Graph,
    pub layout: Layout,
    pub lines: Lines,
    pub current: Vec<Path>,
    pub frames: Vec<Frame<'s>>,
    pub scopes: Vec<HashMap<&'s str, VarId>>,
    /// How many nested functions are around the current code.
    pub nesting: u16,
    /// Nested functions see every write to what they capture, not only earlier ones.
    pub late_capture: bool,
    pub functions: Vec<NestedFunction>,
    /// What a nested function in argument position receives from the call around it.
    pub feed: Option<Value>,
    /// Names the file imports or defines as functions and classes, not values that change.
    pub definitions: HashSet<&'s str>,
    late_arguments: Vec<LateArgument>,
    outer: HashMap<&'s str, VarId>,
    /// Steps that leave the analysed function.
    pub exits: Vec<NodeId>,
    depth: u16,
    deadline: std::time::Instant,
    stopped: Option<FlowError>,
}

pub(super) fn build(request: &Request<'_>, function: &Function<'_>) -> Result<Graph, FlowError> {
    let layout = Layout::scan(function.node, request.deadline)?;
    let start = syntax::line(function.node);
    let mut builder = Builder {
        source: request.source,
        graph: Graph::default(),
        layout,
        lines: Lines { start, end: start, split: true },
        current: Vec::new(),
        frames: Vec::new(),
        scopes: vec![HashMap::new()],
        nesting: 0,
        late_capture: request.language.is_javascript() || request.language == super::SourceKind::Python,
        functions: Vec::new(),
        feed: None,
        definitions: HashSet::new(),
        late_arguments: Vec::new(),
        outer: HashMap::new(),
        exits: Vec::new(),
        depth: 0,
        deadline: request.deadline,
        stopped: None,
    };
    // Every function has an entry that decides nothing.
    builder.emit(NodeKind::Passage, Vec::new(), Vec::new());
    match request.language {
        super::SourceKind::Rust => rust::function(&mut builder, function),
        super::SourceKind::Python => python::function(&mut builder, function, request.root),
        _ => javascript::function(&mut builder, function, request.root),
    }
    builder.finish(function)
}

impl<'s> Builder<'s> {
    fn finish(mut self, function: &Function<'_>) -> Result<Graph, FlowError> {
        match self.stopped.take() {
            Some(FlowError::FunctionTooLarge { .. }) => {
                let lines = function.end_line - function.start_line + 1;
                return Err(FlowError::FunctionTooLarge { lines });
            }
            Some(error) => return Err(error),
            None => {}
        }
        for argument in std::mem::take(&mut self.late_arguments) {
            let held = self.graph.places.vars[argument.callee as usize].function;
            let parameter = held
                .and_then(|held| self.functions.get(held as usize))
                .and_then(|function| function.parameters.get(argument.index).copied());
            if let Some(parameter) = parameter {
                let place = self.root(parameter);
                self.graph.nodes[argument.node as usize].defs.push(Def {
                    place, line: argument.line, strong: false, anytime: true,
                });
            }
        }
        let exit = self.emit(NodeKind::Passage, Vec::new(), Vec::new());
        for &node in &self.exits {
            self.graph.edges.push((node, exit, EdgeKind::Leave));
        }
        self.graph.exit = exit;
        self.graph.nested = self.functions.into_iter().map(|function| function.steps).collect();
        if function.node.has_error() {
            self.graph.assumed.add(Approximation::SyntaxErrorInFunction);
        }
        Ok(self.graph)
    }

    pub fn text(&self, node: Node<'_>) -> &'s str {
        syntax::text(node, self.source)
    }

    pub fn stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// Run `read` one level deeper, or only collect names when that is too deep.
    pub fn nested(&mut self, node: Node<'_>, read: impl FnOnce(&mut Self) -> Value) -> Value {
        if self.stopped() {
            return Value::default();
        }
        if self.depth >= MAX_DEPTH {
            return self.names_only(node);
        }
        self.depth += 1;
        let value = read(self);
        self.depth -= 1;
        value
    }

    fn names_only(&mut self, node: Node<'_>) -> Value {
        let mut value = Value::default();
        let mut cursor = node.walk();
        loop {
            let leaf = cursor.node();
            if matches!(leaf.kind(), "identifier" | "self" | "this" | "shorthand_property_identifier")
                && let Some(var) = self.resolve(self.text(leaf))
            {
                value.uses.extend(self.read(self.root(var), syntax::line(leaf)).uses);
            }
            if cursor.goto_first_child() {
                continue;
            }
            while cursor.node() == node || !cursor.goto_next_sibling() {
                if cursor.node() == node || !cursor.goto_parent() {
                    let mut value = self.step_value(value, self.lines);
                    // Writes in there are missed, so this concerns every slice of the function.
                    self.graph.assumed.add(Approximation::DeepNestingReadAsNames);
                    value.place = None;
                    return value;
                }
            }
        }
    }

    // Nodes.

    pub fn emit(&mut self, kind: NodeKind, uses: Vec<Use>, defs: Vec<Def>) -> NodeId {
        self.emit_at(self.lines, kind, uses, defs)
    }

    pub fn emit_at(&mut self, lines: Lines, kind: NodeKind, uses: Vec<Use>, defs: Vec<Def>) -> NodeId {
        let id = self.graph.nodes.len() as NodeId;
        if id as usize >= MAX_NODES {
            self.stopped.get_or_insert(FlowError::FunctionTooLarge { lines: 0 });
            return id - 1;
        }
        if id.is_multiple_of(128) && std::time::Instant::now() >= self.deadline {
            self.stopped.get_or_insert(FlowError::DeadlineExceeded);
        }
        let mut uses = uses;
        if uses.len() > 1 {
            let mut seen = HashSet::new();
            uses.retain(|read| seen.insert(*read));
        }
        self.graph.nodes.push(FlowNode {
            kind, line: lines.start, end_line: lines.end, uses, defs,
            call: None, thrown_in: None, part: false, ends_nested: false, assumed: Assumptions::default(),
        });
        let mut paths = std::mem::take(&mut self.current);
        paths.sort_unstable_by_key(|&(from, kind)| (from, kind as u8));
        paths.dedup();
        for (from, kind) in paths {
            self.graph.edges.push((from, id, kind));
        }
        self.current.push((id, EdgeKind::Normal));
        id
    }

    pub fn last_node(&self) -> NodeId {
        (self.graph.nodes.len() - 1) as NodeId
    }

    /// Note an assumption on the newest node.
    pub fn assume(&mut self, approximation: Approximation) {
        if let Some(node) = self.graph.nodes.last_mut() {
            node.assumed.add(approximation);
        }
    }

    /// Some path that was not cut by a jump leads here.
    pub fn reachable(&self) -> bool {
        self.current.iter().any(|&(_, kind)| is_taken(kind))
    }

    /// Show what follows with the lines of `node`, unless a whole statement already covers it.
    pub fn enter(&mut self, node: Node<'_>) -> Lines {
        self.enter_header(node, node)
    }

    /// As `enter`, for the part of `start` that ends with `last`.
    pub fn enter_header(&mut self, start: Node<'_>, last: Node<'_>) -> Lines {
        let outer = self.lines;
        if outer.split {
            self.lines = self.layout.lines(syntax::line(start), last, last);
        }
        outer
    }

    /// The lines of a call: from its name to the end of its arguments.
    pub fn call_lines(&self, name: Node<'_>, call: Node<'_>, arguments: Option<Node<'_>>) -> Lines {
        if !self.lines.split {
            return self.lines;
        }
        self.layout.lines(syntax::line(name), arguments.unwrap_or(call), arguments.unwrap_or(name))
    }

    // Names.

    pub fn root(&self, var: VarId) -> PlaceId {
        self.graph.places.vars[var as usize].root
    }

    pub fn declare(&mut self, name: &'s str, kind: VarKind) -> VarId {
        let var = self.graph.places.add(name, kind, self.nesting);
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, var);
        }
        var
    }

    pub fn temporary(&mut self) -> VarId {
        self.graph.places.add("", VarKind::Temporary, self.nesting)
    }

    pub fn resolve(&self, name: &str) -> Option<VarId> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name).copied())
    }

    /// A name that the function does not define.
    pub fn outer(&mut self, name: &'s str) -> VarId {
        if let Some(&var) = self.outer.get(name) {
            return var;
        }
        let var = self.graph.places.add(name, VarKind::Outer, 0);
        self.outer.insert(name, var);
        var
    }

    fn anytime(&self, place: PlaceId) -> bool {
        let variable = self.graph.places.variable(place);
        self.late_capture && variable.nesting < self.nesting && variable.kind != VarKind::Temporary
    }

    pub fn read(&self, place: PlaceId, line: u32) -> Value {
        let anytime = self.anytime(place);
        Value {
            uses: vec![Use { place, line, slot: Slot::Operand, anytime }],
            place: Some(place),
            function: self.graph.places.variable(place).function.filter(|_| !self.graph.places.is_field(place)),
            ..Value::default()
        }
    }

    pub fn define(&self, place: PlaceId, line: u32, strong: bool) -> Def {
        Def { place, line, strong, anytime: self.anytime(place) }
    }

    /// The content of `place` changes, and so does everything reached through it.
    pub fn change(&self, place: PlaceId, line: u32, defs: &mut Vec<Def>) {
        let mut add = |place| {
            if !defs.iter().any(|def| def.place == place) {
                defs.push(self.define(place, line, false));
            }
        };
        add(place);
        aliases::changed_with(&self.graph.places, place).into_iter().for_each(add);
    }

    /// Give a new or reassigned variable its value.
    pub fn bind(&mut self, var: VarId, value: &Value, line: u32) -> Def {
        let place = self.root(var);
        for &target in &value.borrows {
            aliases::link(&mut self.graph.places, place, target);
        }
        if let Some(original) = value.clone_of {
            aliases::link_clones(&mut self.graph.places, place, original);
        }
        for (name, target) in &value.members {
            let (member, _) = self.graph.places.field(place, name);
            aliases::link(&mut self.graph.places, member, *target);
        }
        if value.function.is_some() {
            self.graph.places.vars[var as usize].function = value.function;
        }
        self.define(place, line, true)
    }

    // Values of inner expressions.

    /// Evaluate `value` now and hand on only its result.
    pub fn step_value(&mut self, value: Value, lines: Lines) -> Value {
        let var = self.temporary();
        let def = self.bind(var, &value, lines.start);
        let mut value = value;
        let node = self.emit_at(lines, NodeKind::Statement, std::mem::take(&mut value.uses), vec![def]);
        self.graph.nodes[node as usize].part = true;
        Value { uses: self.read(self.root(var), lines.start).uses, ..value }
    }

    /// Make sure the newest node is the one that produced `value`.
    pub fn evaluated(&mut self, value: Value) -> Value {
        if let [only] = value.uses[..]
            && let Some(last) = self.graph.nodes.last()
            && last.defs.iter().any(|def| def.place == only.place && def.strong)
        {
            return value;
        }
        self.step_value(value, self.lines)
    }

    fn reads_names(&self, value: &Value) -> bool {
        value.uses.iter().any(|read| self.graph.places.variable(read.place).kind != VarKind::Temporary)
    }

    /// Evaluate `value` before `next` runs, when `next` could change what it read.
    pub fn settle(&mut self, value: &mut Value, next: Node<'_>) {
        if !value.uses.is_empty() && self.layout.has_writer(next) && self.reads_names(value) {
            *value = self.step_value(std::mem::take(value), self.lines);
        }
    }

    /// In a statement too long to show whole, give a part on another line its own step.
    pub fn part(&mut self, value: Value, node: Node<'_>) -> Value {
        let start = syntax::line(node);
        if self.lines.split && start != self.lines.start && self.reads_names(&value) {
            let lines = self.layout.lines(start, node, node);
            return self.step_value(value, lines);
        }
        value
    }

    /// Store the value of one branch in the variable that holds the whole expression's value.
    pub fn yield_to(&mut self, result: VarId, value: Value) {
        if self.reachable() {
            let def = self.bind(result, &value, self.lines.start);
            self.emit(NodeKind::Statement, value.uses, vec![def]);
        }
    }

    /// Nothing consumes the value; keep the read itself visible.
    pub fn discard(&mut self, value: Value) {
        if self.reads_names(&value) {
            self.emit(NodeKind::Statement, value.uses, Vec::new());
        }
    }

    pub fn consume(&mut self, sink: Sink, value: Value) {
        match sink {
            Sink::Discard => self.discard(value),
            Sink::Store(result) => self.yield_to(result, value),
            Sink::Leave => self.leave_with(value, false),
        }
    }

    /// Hand on the value a temporary holds.
    pub fn result(&self, result: VarId) -> Value {
        let variable = &self.graph.places.vars[result as usize];
        let borrows = variable.aliases.iter().map(|&(_, target)| target).collect();
        Value { borrows, place: None, ..self.read(variable.root, self.lines.start) }
    }

    pub fn late_argument(&mut self, callee: VarId, index: usize, node: NodeId, line: u32) {
        self.late_arguments.push(LateArgument { callee, index, node, line });
    }
}

//! Writes the targets of JavaScript and Python assignments, including destructuring.

use tree_sitter::Node;

use super::Approximation;
use super::builder::Builder;
use super::builder::Value;
use super::graph::Def;
use super::graph::NodeKind;
use super::graph::PlaceId;
use super::graph::Slot;
use super::graph::Use;
use super::graph::VarId;
use super::syntax::line;

/// The steps of one assignment, collected before any of its targets changes.
pub(super) struct Targets {
    kind: NodeKind,
    /// Written from the whole value.
    defs: Vec<Def>,
    /// Read to find the targets, such as the index in `a[i] = value`.
    uses: Vec<Use>,
    /// Written from one named part of the value.
    parts: Vec<(Use, Def)>,
    /// A target is also known under another name.
    aliased: bool,
}

/// The value that one target gets.
#[derive(Clone)]
pub(super) struct Source {
    /// The named part of the assigned value, when it has a name.
    pub place: Option<PlaceId>,
    /// `place` is a field of the value, not all of it.
    pub part: bool,
}

impl Source {
    pub fn of(value: &Value) -> Self {
        Self { place: value.place.filter(|_| !value.partial), part: false }
    }

    pub fn field(&self, b: &mut Builder<'_>, name: &str) -> Self {
        let place = self.place.map(|place| b.graph.places.field(place, name).0);
        Self { place, part: place.is_some() }
    }
}

impl Targets {
    pub fn new(kind: NodeKind) -> Self {
        Self { kind, defs: Vec::new(), uses: Vec::new(), parts: Vec::new(), aliased: false }
    }

    /// Another input of the written value, such as a default.
    pub fn read(&mut self, value: Value) {
        self.uses.extend(value.uses);
    }

    pub fn variable(&mut self, b: &mut Builder<'_>, var: VarId, value: &Value, source: &Source, node: Node<'_>) {
        let own = Value {
            borrows: match source.place {
                Some(place) if !value.borrows.is_empty() => vec![place],
                _ => value.borrows.clone(),
            },
            function: value.function.filter(|_| !source.part),
            members: if source.part { Vec::new() } else { value.members.clone() },
            ..Value::default()
        };
        let def = b.bind(var, &own, line(node));
        match source.place {
            Some(place) if source.part => {
                let anytime = value.uses.iter().any(|read| read.anytime);
                self.parts.push((Use { place, line: line(node), slot: Slot::Operand, anytime }, def));
            }
            _ => self.defs.push(def),
        }
    }

    /// Write to what the expression `written` names.
    pub fn place(&mut self, b: &Builder<'_>, written: Value, compound: bool, node: Node<'_>) {
        match written.place {
            Some(place) => {
                let mut defs = Vec::new();
                b.change(place, line(node), &mut defs);
                defs[0].strong = !written.partial && !compound;
                if defs.len() > 1 {
                    self.aliased = true;
                    // Which object changes depends on what the written name stands for.
                    let base = b.graph.places.variable(place).root;
                    self.uses.extend(b.read(base, line(node)).uses);
                }
                self.defs.extend(defs);
            }
            None => {
                self.aliased = true;
                for &place in &written.borrows {
                    b.change(place, line(node), &mut self.defs);
                }
            }
        }
        self.uses.extend(written.uses.into_iter().filter(|read| compound || written.partial || Some(read.place) != written.place));
    }

    pub fn emit(self, b: &mut Builder<'_>, value: &Value) {
        let extra = !self.uses.is_empty();
        for (read, def) in self.parts {
            let mut uses = vec![read];
            uses.extend(&self.uses);
            b.emit(self.kind, uses, vec![def]);
        }
        if !self.defs.is_empty() || extra && self.kind == NodeKind::Statement {
            let mut uses = value.uses.clone();
            uses.extend(self.uses);
            b.emit(self.kind, uses, self.defs);
            if self.aliased {
                b.assume(Approximation::AliasesFollowedByName);
            }
        }
    }
}

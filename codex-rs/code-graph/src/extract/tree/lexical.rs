//! Follows what names mean, and which symbol is being read, while an extractor walks a file.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use tree_sitter::Node;

use super::column;
use super::end_line;
use super::line;
use crate::facts::Arity;
use crate::facts::DOC_BYTES;
use crate::facts::ExprId;
use crate::facts::FactsBuilder;
use crate::facts::Import;
use crate::facts::NameId;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::SIGNATURE_BYTES;
use crate::facts::Symbol;
use crate::facts::SymbolId;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::facts::Visibility;
use crate::facts::one_line;

/// Longer member chains count as unknown, so that following a type stays cheap.
const MAX_CHAIN: usize = 12;

/// What a name declared below the file's own level stands for.
#[derive(Clone, Copy)]
pub(in crate::extract) enum Binding {
    /// A parameter or variable: reading it is not a fact, but its type is.
    Local(ExprId),
    /// An import, or a definition that is a symbol of its own: using it is a fact.
    Symbol,
}

/// The surroundings of the node being read.
#[derive(Clone, Copy, Default)]
pub(in crate::extract) struct Context {
    /// The innermost callable, type, constant or module.
    pub symbol: Option<SymbolId>,
    /// The type that `this` or `self` stands for.
    pub owner: Option<NameId>,
    /// The first type that `owner` extends.
    pub base: Option<NameId>,
    /// The symbol of `owner`.
    pub owner_symbol: Option<SymbolId>,
    /// Names declared here belong to a function or block, not to the file.
    pub local: bool,
    pub constructor: bool,
    pub test: bool,
    pub module: NameId,
}

/// How a used name is reached.
#[derive(Clone, Copy)]
pub(in crate::extract) enum Target<'q> {
    Bare,
    /// `path.name`, where the path starts at a name that is not a local.
    Path(&'q str),
    /// `value.name`.
    Member(ExprId),
}

/// The parts of a symbol that its extractor decides.
pub(in crate::extract) struct Definition<'t, 'n> {
    pub name: &'n str,
    pub name_node: Node<'t>,
    pub kind: SymbolKind,
    /// The symbol covers the source from the start of `first` to the end of `last`.
    pub first: Node<'t>,
    pub last: Node<'t>,
    pub signature: Range<usize>,
    /// Documentation from inside the definition; otherwise the comment above is used.
    pub doc: Option<&'n str>,
    /// Overrides the innermost symbol around the definition.
    pub parent: Option<SymbolId>,
    pub owner: Option<NameId>,
    pub arity: Option<Arity>,
    pub takes_receiver: bool,
    pub value_type: Option<NameId>,
    pub visibility: Visibility,
    pub test: bool,
    pub entry: bool,
}

impl<'t, 'n> Definition<'t, 'n> {
    pub(in crate::extract) fn new(
        name: &'n str,
        name_node: Node<'t>,
        kind: SymbolKind,
        whole: Node<'t>,
    ) -> Self {
        Self {
            name,
            name_node,
            kind,
            first: whole,
            last: whole,
            signature: whole.byte_range(),
            doc: None,
            parent: None,
            owner: None,
            arity: None,
            takes_receiver: false,
            value_type: None,
            visibility: Visibility::Private,
            test: false,
            entry: false,
        }
    }
}

/// The run of comments read last, which documents a definition that starts right below it.
struct CommentRun {
    range: Range<usize>,
    end_row: usize,
    single_line: bool,
}

struct Frame<'s> {
    context: Context,
    declared: Vec<Cow<'s, str>>,
}

pub(in crate::extract) struct Scopes<'s, 'b> {
    pub source: &'s str,
    pub builder: &'b mut FactsBuilder,
    /// The type of a value that the file says nothing about.
    pub unknown: ExprId,
    frames: Vec<Frame<'s>>,
    /// Every binding of a name with the depth of its frame, innermost last.
    bindings: HashMap<Cow<'s, str>, Vec<(usize, Binding)>>,
    comment: Option<CommentRun>,
}

impl<'s, 'b> Scopes<'s, 'b> {
    pub(in crate::extract) fn new(source: &'s str, builder: &'b mut FactsBuilder) -> Self {
        let empty = builder.intern("");
        let unknown = builder.expression(TypeExpr::Written(empty));
        let context = Context {
            module: empty,
            ..Context::default()
        };
        Self {
            source,
            builder,
            unknown,
            frames: vec![Frame {
                context,
                declared: Vec::new(),
            }],
            bindings: HashMap::new(),
            comment: None,
        }
    }

    pub(in crate::extract) fn context(&self) -> Context {
        self.frames
            .last()
            .map(|frame| frame.context)
            .unwrap_or_default()
    }

    pub(in crate::extract) fn enter(&mut self, context: Context) {
        self.frames.push(Frame {
            context,
            declared: Vec::new(),
        });
    }

    pub(in crate::extract) fn leave(&mut self) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        for name in frame.declared {
            if let Some(bindings) = self.bindings.get_mut(&name) {
                bindings.pop();
            }
        }
    }

    /// Declares a name in the innermost scope, replacing what it meant there.
    pub(in crate::extract) fn declare(&mut self, name: impl Into<Cow<'s, str>>, binding: Binding) {
        let name = name.into();
        let depth = self.frames.len();
        let bindings = self.bindings.entry(name.clone()).or_default();
        match bindings.last_mut() {
            Some((declared_at, current)) if *declared_at == depth => *current = binding,
            _ => {
                bindings.push((depth, binding));
                if let Some(frame) = self.frames.last_mut() {
                    frame.declared.push(name);
                }
            }
        }
    }

    pub(in crate::extract) fn declare_if_new(&mut self, name: &'s str, binding: Binding) {
        let depth = self.frames.len();
        let last = self.bindings.get(name).and_then(|bindings| bindings.last());
        if last.is_none_or(|(declared_at, _)| *declared_at != depth) {
            self.declare(name, binding);
        }
    }

    /// `None` when the name belongs to the file itself or to nothing in it.
    pub(in crate::extract) fn lookup(&self, name: &str) -> Option<Binding> {
        self.bindings.get(name)?.last().map(|(_, binding)| *binding)
    }

    pub(in crate::extract) fn is_local(&self, name: &str) -> bool {
        matches!(self.lookup(name), Some(Binding::Local(_)))
    }

    /// Gives a local a type if none is known yet.
    pub(in crate::extract) fn refine(&mut self, name: &str, known: ExprId) {
        if let Some((_, Binding::Local(current))) =
            self.bindings.get_mut(name).and_then(|all| all.last_mut())
            && *current == self.unknown
        {
            *current = known;
        }
    }

    pub(in crate::extract) fn written(&mut self, type_text: &str) -> ExprId {
        let name = self.intern_line(type_text);
        self.builder.expression(TypeExpr::Written(name))
    }

    pub(in crate::extract) fn intern_line(&mut self, text: &str) -> NameId {
        let line = self.snippet(text, SIGNATURE_BYTES);
        self.builder.intern(&line)
    }

    /// The name of a type that an expression was written with.
    pub(in crate::extract) fn written_name(&self, expression: ExprId) -> Option<NameId> {
        match self.builder.facts.expressions.get(expression as usize) {
            Some(TypeExpr::Written(name)) if expression != self.unknown => Some(*name),
            _ => None,
        }
    }

    /// The type of `base.name`, or of `base.name(..)` when called.
    pub(in crate::extract) fn member_type(
        &mut self,
        base: ExprId,
        name: &str,
        called: bool,
    ) -> ExprId {
        let mut link = base;
        for _ in 0..MAX_CHAIN {
            match self.builder.facts.expressions.get(link as usize) {
                Some(TypeExpr::Field(next, _) | TypeExpr::Method(next, _)) => link = *next,
                _ if link == self.unknown => return self.unknown,
                _ => {
                    let name = self.builder.intern(name);
                    let member = if called {
                        TypeExpr::Method(base, name)
                    } else {
                        TypeExpr::Field(base, name)
                    };
                    return self.builder.expression(member);
                }
            }
        }
        self.unknown
    }

    /// One line of source. Cutting first keeps the cost independent of the text's length.
    pub(in crate::extract) fn snippet(&self, text: &str, limit: usize) -> Box<str> {
        one_line(&text[..text.floor_char_boundary(limit * 4)], limit)
    }

    pub(in crate::extract) fn refer(
        &mut self,
        at: Node<'_>,
        name: &str,
        kind: ReferenceKind,
        target: Target<'_>,
        arguments: Option<u16>,
    ) {
        if name.is_empty() {
            return;
        }
        let (qualifier, receiver) = match target {
            Target::Bare => (None, None),
            Target::Path(path) => (Some(self.builder.intern(path)), None),
            Target::Member(value) => (None, Some(value)),
        };
        let reference = Reference {
            name: self.builder.intern(name),
            qualifier,
            receiver,
            kind,
            arguments,
            scope: self.context().symbol,
            line: line(at),
            column: column(at),
        };
        self.builder.facts.references.push(reference);
    }

    pub(in crate::extract) fn define(&mut self, definition: Definition<'_, '_>) -> SymbolId {
        let context = self.context();
        let doc = match definition.doc {
            Some(doc) => one_line(doc, DOC_BYTES),
            None => self.comment_above(definition.first),
        };
        let signature = self.source.get(definition.signature).unwrap_or_default();
        let symbol = Symbol {
            name: self.builder.intern(definition.name),
            kind: definition.kind,
            owner: definition.owner,
            implements: None,
            parent: definition.parent.or(context.symbol),
            module: context.module,
            start_line: line(definition.first),
            end_line: end_line(definition.last),
            name_line: line(definition.name_node),
            start_byte: definition.first.start_byte() as u32,
            end_byte: definition.last.end_byte() as u32,
            signature: self.snippet(signature, SIGNATURE_BYTES),
            doc,
            arity: definition.arity,
            takes_receiver: definition.takes_receiver,
            value_type: definition.value_type,
            visibility: definition.visibility,
            test: definition.test || context.test,
            entry: definition.entry,
        };
        self.builder.symbol(symbol)
    }

    /// An import of `item`, or of the module itself, under `alias`.
    pub(in crate::extract) fn import(
        &mut self,
        at: Node<'_>,
        source: &str,
        alias: &str,
        item: Option<&str>,
    ) {
        self.add_import(at, source, alias, item, false, false);
    }

    /// Makes the name `alias` of this file stand for `item` of `source`.
    pub(in crate::extract) fn export_alias(
        &mut self,
        at: Node<'_>,
        source: &str,
        alias: &str,
        item: Option<&str>,
    ) {
        self.add_import(at, source, alias, item, false, true);
    }

    pub(in crate::extract) fn import_all(&mut self, at: Node<'_>, source: &str, exported: bool) {
        self.add_import(at, source, "", None, true, exported);
    }

    fn add_import(
        &mut self,
        at: Node<'_>,
        source: &str,
        alias: &str,
        item: Option<&str>,
        glob: bool,
        exported: bool,
    ) {
        let import = Import {
            alias: self.builder.intern(alias),
            source: self.builder.intern(source),
            item: item.map(|item| self.builder.intern(item)),
            glob,
            exported,
            module: self.context().module,
            line: line(at),
        };
        self.builder.facts.imports.push(import);
    }

    pub(in crate::extract) fn comment(&mut self, node: Node<'_>) {
        let range = node.byte_range();
        let text = self.source.get(range.clone()).unwrap_or_default();
        let position = node.start_position();
        let indentation = self
            .source
            .get(range.start.saturating_sub(position.column)..range.start);
        if text.starts_with("#!")
            || !indentation.is_some_and(|before| before.trim_start().is_empty())
        {
            return;
        }
        let single_line = text.starts_with("//") || text.starts_with('#');
        let end_row = node.end_position().row;
        match &mut self.comment {
            Some(run) if single_line && run.single_line && run.end_row + 1 == position.row => {
                run.range.end = range.end;
                run.end_row = end_row;
            }
            _ => {
                self.comment = Some(CommentRun {
                    range,
                    end_row,
                    single_line,
                })
            }
        }
    }

    fn comment_above(&self, first: Node<'_>) -> Box<str> {
        match &self.comment {
            Some(run)
                if run.range.end <= first.start_byte()
                    && run.end_row + 1 >= first.start_position().row =>
            {
                self.comment_text(run.range.clone())
            }
            _ => Box::default(),
        }
    }

    /// A comment without its markers.
    pub(in crate::extract) fn comment_text(&self, range: Range<usize>) -> Box<str> {
        let text = self.source.get(range).unwrap_or_default();
        let mut plain = String::new();
        for line in text[..text.floor_char_boundary(DOC_BYTES * 4)].lines() {
            let line = line.trim();
            let line = line.strip_prefix("<#").unwrap_or(line);
            let line = line
                .strip_suffix("*/")
                .or_else(|| line.strip_suffix("#>"))
                .unwrap_or(line);
            plain.push_str(line.trim_start_matches(['/', '*', '#', '!']));
            plain.push('\n');
        }
        one_line(&plain, DOC_BYTES)
    }
}

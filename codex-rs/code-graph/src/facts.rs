//! What one source file states about itself: its symbols, references, imports and types.
//! Extractors fill this in from a syntax tree; nothing here looks at another file.

use std::collections::HashMap;
use std::hash::Hasher;

/// Index into `FileFacts::names`.
pub type NameId = u32;
/// Index into `FileFacts::symbols`.
pub type SymbolId = u32;
/// Index into `FileFacts::expressions`.
pub type ExprId = u32;

#[derive(Debug, Default)]
pub struct FileFacts {
    pub names: Vec<Box<str>>,
    pub symbols: Vec<Symbol>,
    pub references: Vec<Reference>,
    pub imports: Vec<Import>,
    pub expressions: Vec<TypeExpr>,
    /// Rust `mod name;` declarations, which decide where other files sit.
    pub modules: Vec<ModuleDeclaration>,
    /// False when the parser had to recover, so facts may be missing.
    pub parse_complete: bool,
    pub lines: u32,
    /// Equal for two texts that differ only in line endings, whose symbols have the same numbers.
    pub fingerprint: u64,
}

impl FileFacts {
    pub fn name(&self, id: NameId) -> &str {
        self.names.get(id as usize).map_or("", |name| name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Struct,
    Enum,
    Union,
    Class,
    Trait,
    Interface,
    TypeAlias,
    Constant,
    Variable,
    Macro,
    Module,
    Field,
    Variant,
}

impl SymbolKind {
    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Method | Self::Macro)
    }

    /// Kinds that own members and can be a receiver's type.
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Struct | Self::Enum | Self::Union | Self::Class | Self::Trait | Self::Interface | Self::TypeAlias
        )
    }
}

/// How many arguments a callable accepts, without its receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arity {
    pub min: u16,
    /// `u16::MAX` when the callable is variadic.
    pub max: u16,
}

impl Arity {
    pub fn exactly(count: usize) -> Self {
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        Self { min: count, max: count }
    }

    pub fn accepts(self, count: u16) -> bool {
        self.min <= count && count <= self.max
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Private,
    /// Visible beyond its module, but not outside its package.
    Package,
    Public,
}

#[derive(Debug)]
pub struct Symbol {
    pub name: NameId,
    pub kind: SymbolKind,
    /// The type or class this is a member of, without generic arguments.
    pub owner: Option<NameId>,
    /// The trait or interface whose member this implements, without generic arguments.
    pub implements: Option<NameId>,
    /// The innermost symbol whose source contains this one.
    pub parent: Option<SymbolId>,
    /// Path of the inline modules around it, joined with `::`; empty at the file's own level.
    pub module: NameId,
    pub start_line: u32,
    pub end_line: u32,
    /// The line that holds the name.
    pub name_line: u32,
    pub start_byte: u32,
    pub end_byte: u32,
    /// The declaration without its body, on one line, at most `SIGNATURE_BYTES`.
    pub signature: Box<str>,
    /// Leading documentation as plain text, at most `DOC_BYTES`.
    pub doc: Box<str>,
    /// Only for callables.
    pub arity: Option<Arity>,
    /// A method called on a value rather than on its type.
    pub takes_receiver: bool,
    /// The written return type of a callable, or the written type of a field, constant or variable.
    pub value_type: Option<NameId>,
    pub visibility: Visibility,
    pub test: bool,
    /// Something outside the indexed source can run or use this: `main`, an exported
    /// C symbol, a framework hook, a derive or attribute macro target.
    pub entry: bool,
}

pub const SIGNATURE_BYTES: usize = 240;
pub const DOC_BYTES: usize = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceKind {
    /// `name(..)`, `path::name(..)` or `value.name(..)`.
    Call,
    /// A value of the type is built: `Name { .. }`, `new Name(..)`, or a variant with data.
    Construct,
    /// `name!(..)` or a decorator.
    Macro,
    /// Named in a type position.
    Type,
    /// A trait or interface in an `impl`, `extends` or `implements` clause.
    Implement,
    /// Read without a call, such as a constant or a function passed as a value.
    Value,
    /// `value.name` without a call.
    Field,
    /// The target of an assignment: `value.name = ..` or `NAME = ..`.
    Write,
}

#[derive(Debug)]
pub struct Reference {
    /// The last segment, as written.
    pub name: NameId,
    /// What is written before the last segment of a path: `a::b` of `a::b::c()`,
    /// a type of `Type::new()`, or the namespace of a namespace import.
    pub qualifier: Option<NameId>,
    /// The value the member is taken from, for `value.name`.
    pub receiver: Option<ExprId>,
    pub kind: ReferenceKind,
    /// Arguments of a call. For a Rust struct literal, its fields, unless `..base` fills in others.
    pub arguments: Option<u16>,
    /// The innermost callable, type or constant around it.
    pub scope: Option<SymbolId>,
    pub line: u32,
    /// One-based, in bytes.
    pub column: u32,
}

/// What an expression's type is, as far as its own file can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeExpr {
    /// A type someone wrote: an annotation, a parameter type, `Type { .. }` or `new Type()`.
    Written(NameId),
    /// `self`, `Self` or `this`.
    Owner,
    /// `base.name`.
    Field(ExprId, NameId),
    /// `base.name(..)`.
    Method(ExprId, NameId),
    /// The result of calling a written path, such as `Store::open` or `open`.
    Call(NameId),
    /// A name that is not a local: a constant, a static or an imported value.
    Named(NameId),
}

/// One name that an import brings into scope.
#[derive(Debug)]
pub struct Import {
    /// The name in this file; empty for a glob or a side-effect import.
    pub alias: NameId,
    /// Rust: the whole path. Otherwise the module as written: `./store`, `pkg.mod`.
    pub source: NameId,
    /// The name inside `source`; `None` when the alias is the module itself.
    /// JavaScript default exports use `default`. Rust paths leave this `None`.
    pub item: Option<NameId>,
    pub glob: bool,
    /// Re-exported, so other files can reach the name through this one.
    pub exported: bool,
    /// Inline module that holds the import, as in `Symbol::module`.
    pub module: NameId,
    pub line: u32,
}

#[derive(Debug)]
pub struct ModuleDeclaration {
    /// Inline module path that holds the declaration.
    pub parent: NameId,
    pub name: NameId,
    /// The literal of a `#[path = ".."]` attribute.
    pub path: Option<NameId>,
    pub test: bool,
}

/// Builds `FileFacts`, storing each distinct text once.
#[derive(Default)]
pub struct FactsBuilder {
    pub facts: FileFacts,
    name_ids: HashMap<Box<str>, NameId>,
    expression_ids: HashMap<TypeExpr, ExprId>,
}

impl FactsBuilder {
    pub fn intern(&mut self, text: &str) -> NameId {
        if let Some(&id) = self.name_ids.get(text) {
            return id;
        }
        let id = self.facts.names.len() as NameId;
        self.facts.names.push(text.into());
        self.name_ids.insert(text.into(), id);
        id
    }

    pub fn expression(&mut self, expression: TypeExpr) -> ExprId {
        if let Some(&id) = self.expression_ids.get(&expression) {
            return id;
        }
        let id = self.facts.expressions.len() as ExprId;
        self.facts.expressions.push(expression);
        self.expression_ids.insert(expression, id);
        id
    }

    pub fn symbol(&mut self, symbol: Symbol) -> SymbolId {
        self.facts.symbols.push(symbol);
        (self.facts.symbols.len() - 1) as SymbolId
    }

    pub fn finish(mut self, tree: &tree_sitter::Tree, source: &str) -> FileFacts {
        self.facts.parse_complete = !tree.root_node().has_error();
        self.facts.lines = memchr::memchr_iter(b'\n', source.as_bytes()).count() as u32
            + u32::from(!source.is_empty() && !source.ends_with('\n'));
        self.facts.fingerprint = fingerprint(source);
        self.facts
    }
}

fn fingerprint(source: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    for line in source.split('\r') {
        hasher.write(line.as_bytes());
    }
    hasher.finish()
}

/// Collapse runs of whitespace and cut at a character boundary.
pub fn one_line(text: &str, limit: usize) -> Box<str> {
    let mut line = String::with_capacity(text.len().min(limit));
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
        if line.len() > limit {
            line.truncate(line.floor_char_boundary(limit.saturating_sub('…'.len_utf8())));
            line.push('…');
            break;
        }
    }
    line.into_boxed_str()
}

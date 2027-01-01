//! Owns what one Rust source declares and names, as its text alone shows it.
//!
//! Nothing here looks at another file. What the text cannot show, such as the names that a macro
//! declares, makes its scope open, and no name is ever called missing from an open scope.

use std::collections::HashMap;
use std::collections::HashSet;

pub(crate) type Name = Box<str>;
/// The segments of a path. A path that starts at the external crates has an empty first segment.
pub(crate) type Path = Box<[Name]>;

/// The scope of the whole file.
pub(crate) const FILE_SCOPE: u32 = 0;

#[derive(Default, PartialEq)]
pub(crate) struct Facts {
    /// The scope at index 0 is that of the file.
    pub(crate) scopes: Vec<Scope>,
    pub(crate) references: Vec<Reference>,
    pub(crate) literals: Vec<Literal>,
    pub(crate) field_uses: Vec<FieldUse>,
    pub(crate) matches: Vec<Match>,
    /// The last names of types with an implementation of `Deref`, which hands out the fields of another type.
    pub(crate) dereferenced: HashSet<Name>,
    /// Further names of types, with the last name of the type behind them if it has one.
    pub(crate) aliases: Vec<(Name, Option<Name>)>,
    /// Other files can call `Deref` something else because of this one.
    pub(crate) has_renamed_deref: bool,
    pub(crate) macros: Macros,
}

#[derive(Default, PartialEq)]
pub(crate) struct Macros {
    /// Those that stand at the root of the crate, wherever they are written.
    pub(crate) exported: Vec<Name>,
    pub(crate) defined: Vec<DefinedMacro>,
    /// Those that stand in the place of items.
    pub(crate) called_for_items: HashSet<Name>,
    /// The type names that a macro here is given or writes, which it can write implementations for.
    pub(crate) types: HashSet<Name>,
}

#[derive(PartialEq)]
pub(crate) struct DefinedMacro {
    pub(crate) name: Name,
    /// Its text defines macros at the root of the crate.
    pub(crate) exports: bool,
    /// Its text holds the beginning of an item.
    pub(crate) declares: bool,
    /// The words of its text. It cannot make up a name that is neither here nor in what it is given.
    pub(crate) words: HashSet<Name>,
    /// The macros that its text calls, by their last names.
    pub(crate) calls: Vec<Name>,
}

#[derive(PartialEq)]
pub(crate) struct MacroCall {
    pub(crate) name: Name,
    /// The words that it is given. None are kept for one that usually stands for a value.
    pub(crate) words: HashSet<Name>,
    /// It stands in the place of an item, not of a statement.
    pub(crate) is_item: bool,
}

/// A module, or a block or generic item whose names only the code inside sees.
#[derive(Default, PartialEq)]
pub(crate) struct Scope {
    /// The scope around it in this file.
    pub(crate) parent: Option<u32>,
    /// The module that it belongs to, which is itself for a module.
    pub(crate) module: u32,
    pub(crate) items: Vec<Item>,
    pub(crate) by_name: HashMap<Name, Vec<u32>>,
    pub(crate) imports: Vec<Import>,
    pub(crate) modules: Vec<ModuleDeclaration>,
    /// It can hold names that the text does not show.
    pub(crate) is_open: bool,
    /// The macros that stand where it can hold items.
    pub(crate) calls: Vec<MacroCall>,
    /// What `Self` means here.
    pub(crate) self_type: Option<SelfType>,
}

#[derive(Clone, PartialEq)]
pub(crate) struct SelfType {
    pub(crate) path: Path,
    /// The scope that the path was written in.
    pub(crate) scope: u32,
}

/// Who can name something from outside its module and the modules inside.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Visibility {
    /// Nobody, or only some modules of the crate.
    #[default]
    Private,
    Crate,
    Public,
}

/// Where a declaration exists.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Presence {
    pub(crate) visibility: Visibility,
    /// Every build that reads the file has it.
    pub(crate) is_certain: bool,
}

#[derive(PartialEq)]
pub(crate) struct Item {
    pub(crate) name: Name,
    pub(crate) shape: Shape,
    pub(crate) presence: Presence,
    /// Nothing but what is written here can implement traits for it, as far as its own text tells.
    pub(crate) is_plain: bool,
    /// It names a type or a trait, so nothing else in its scope can be a type or module of this name.
    pub(crate) is_type: bool,
    /// The types that the fields of a struct or enum name, with `!` for one that has no values.
    pub(crate) mentions: Vec<Name>,
}

#[derive(PartialEq)]
pub(crate) enum Shape {
    Fields(Vec<Field>),
    Enum(Vec<Variant>),
    /// A type or value of which nothing more is known here.
    Other,
    /// A generic parameter, which can stand for anything.
    Parameter,
    Crate,
}

/// The type of a value, as far as its fields are concerned.
#[derive(Clone, PartialEq)]
pub(crate) struct Held {
    pub(crate) path: Path,
    /// It is inside a pointer of the standard library, by the name of that.
    pub(crate) is_wrapped: bool,
}

#[derive(PartialEq)]
pub(crate) struct Field {
    pub(crate) name: Name,
    /// Only some builds have it.
    pub(crate) is_conditional: bool,
    pub(crate) held: Option<Held>,
}

#[derive(PartialEq)]
pub(crate) struct Variant {
    pub(crate) name: Name,
    pub(crate) is_conditional: bool,
    /// The types of its payload. A `match` need not name a variant that can have no values.
    pub(crate) mentions: Vec<Name>,
    pub(crate) fields: Option<Vec<Field>>,
}

#[derive(PartialEq)]
pub(crate) struct Import {
    pub(crate) path: Path,
    /// None for a glob, and for an import that only brings in a trait's methods.
    pub(crate) binding: Option<Name>,
    pub(crate) is_glob: bool,
    pub(crate) presence: Presence,
}

#[derive(PartialEq)]
pub(crate) struct ModuleDeclaration {
    pub(crate) name: Name,
    pub(crate) line: u32,
    /// The scope of its body when the body is in this file.
    pub(crate) body: Option<u32>,
    /// The file that an attribute gives it.
    pub(crate) file: Option<Name>,
    pub(crate) presence: Presence,
    /// Only test builds have it.
    pub(crate) is_test: bool,
}

#[derive(PartialEq)]
pub(crate) struct Reference {
    pub(crate) scope: u32,
    pub(crate) line: u32,
    pub(crate) path: Path,
    pub(crate) is_import: bool,
    /// Every build that reads this file compiles it as written.
    pub(crate) is_certain: bool,
    pub(crate) is_test: bool,
}

/// A struct expression, or a pattern that takes a struct apart.
#[derive(PartialEq)]
pub(crate) struct Literal {
    pub(crate) scope: u32,
    pub(crate) line: u32,
    pub(crate) path: Path,
    pub(crate) fields: Vec<Name>,
    /// It names every field, because nothing stands for the others.
    pub(crate) is_complete: bool,
    pub(crate) is_pattern: bool,
    pub(crate) is_test: bool,
}

#[derive(PartialEq)]
pub(crate) struct FieldUse {
    /// The scope that the type was written in.
    pub(crate) scope: u32,
    pub(crate) line: u32,
    /// The declared type of the value that the chain starts at.
    pub(crate) owner: Held,
    pub(crate) fields: Vec<Name>,
    /// A macro that is known by its name was given the value. Another one of that name could take the name.
    pub(crate) is_given_to_macro: bool,
    pub(crate) is_test: bool,
}

/// A `match` in which every arm names a variant and nothing stands for the others.
#[derive(PartialEq)]
pub(crate) struct Match {
    pub(crate) scope: u32,
    pub(crate) line: u32,
    pub(crate) arms: Vec<Path>,
    pub(crate) is_test: bool,
}

impl Facts {
    /// Of a source that could not be read: it can hold anything.
    pub(crate) fn unreadable() -> Self {
        Self { scopes: vec![Scope { is_open: true, ..Scope::default() }], ..Self::default() }
    }

    pub(crate) fn scope(&self, index: u32) -> &Scope {
        &self.scopes[index as usize]
    }

    /// The same facts wherever they stand in the file.
    pub(crate) fn without_lines(mut self) -> Self {
        self.references.iter_mut().for_each(|reference| reference.line = 0);
        self.literals.iter_mut().for_each(|literal| literal.line = 0);
        self.field_uses.iter_mut().for_each(|field_use| field_use.line = 0);
        self.matches.iter_mut().for_each(|each| each.line = 0);
        self.scopes.iter_mut().flat_map(|scope| &mut scope.modules).for_each(|module| module.line = 0);
        self
    }
}

impl Scope {
    pub(crate) fn declare(&mut self, item: Item) {
        self.by_name.entry(item.name.clone()).or_default().push(self.items.len() as u32);
        self.items.push(item);
    }
}

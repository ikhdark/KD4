//! Works out which symbol a receiver's type is, by following written types across files.

use std::collections::HashMap;

use crate::facts::ExprId;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::graph::Sym;
use crate::members::Members;
use crate::scopes::Lookup;
use crate::scopes::ScopeId;
use crate::scopes::Target;
use crate::scopes::segments;

/// Longest chain of fields, calls and aliases that one receiver is followed through.
const MAX_STEPS: u8 = 16;

/// Types that stand for the value inside them: its members are called on them directly.
const TRANSPARENT: [&str; 18] = [
    "Box", "Arc", "Rc", "Pin", "Cow", "MutexGuard", "RwLockReadGuard", "RwLockWriteGuard", "OwnedMutexGuard",
    "Ref", "RefMut", "LazyLock", "Lazy", "Promise", "Awaited", "Readonly", "Partial", "Required",
];

/// Types with members of their own around the value inside them.
const CONTAINERS: [&str; 31] = [
    "Option", "Result", "Weak", "Cell", "RefCell", "Mutex", "RwLock", "OnceLock", "OnceCell", "ArcSwap",
    "ArcSwapOption", "Vec", "VecDeque", "HashSet", "BTreeSet", "IndexSet", "Poll", "JoinHandle", "Array",
    "ReadonlyArray", "Set", "Optional", "list", "List", "Sequence", "Iterable", "Iterator", "Type", "type",
    "Receiver", "Sender",
];

/// Maps hand out their values.
const MAPS: [&str; 8] = ["HashMap", "BTreeMap", "IndexMap", "Map", "Record", "dict", "Dict", "Mapping"];

/// Methods of containers that take one layer off.
const UNWRAPPING: [&str; 16] = [
    "unwrap", "expect", "unwrap_or_default", "unwrap_or_else", "unwrap_or", "lock", "read", "write", "try_lock",
    "borrow", "borrow_mut", "into_inner", "load", "load_full", "recv", "get_or_init",
];

/// Methods that give back their receiver, or another container of the same values.
const PASS_THROUGH: [&str; 30] = [
    "clone", "cloned", "copied", "as_ref", "as_mut", "as_deref", "as_deref_mut", "ok", "ok_or", "ok_or_else",
    "map_err", "iter", "iter_mut", "into_iter", "values", "values_mut", "get", "get_mut", "first", "last", "next",
    "pop", "pop_front", "pop_back", "take", "replace", "to_owned", "upgrade", "filter", "rev",
];
/// Methods that containers and wrappers answer themselves. On a wrapped value they say
/// nothing about a member of the same name on the type inside.
const CONTAINER_METHODS: [&str; 44] = [
    "len", "is_empty", "push", "push_back", "push_front", "insert", "remove", "contains", "contains_key",
    "extend", "clear", "drain", "retain", "sort", "sort_by", "sort_by_key", "map", "and_then", "is_some",
    "is_none", "is_ok", "is_err", "or_else", "or", "collect", "count", "any", "all", "fold", "chain", "zip",
    "enumerate", "flatten", "flat_map", "filter_map", "entry", "keys", "join", "forEach", "then", "catch",
    "slice", "includes", "set",
];

/// Names so common outside the tree that an unknown receiver says nothing.
const COMMON_METHODS: [&str; 46] = [
    "to_string", "into", "from", "try_into", "try_from", "parse", "as_str", "as_bytes", "as_path", "to_vec",
    "trim", "split", "lines", "chars", "bytes", "starts_with", "ends_with", "eq", "cmp", "partial_cmp", "hash",
    "fmt", "default", "send", "recv", "poll", "spawn", "abort", "flush", "close", "drop", "display", "exists",
    "path", "min", "max", "start", "end", "toString", "push", "append", "items", "add", "update", "format",
    "encode",
];

pub(crate) fn is_common_method(name: &str) -> bool {
    COMMON_METHODS.contains(&name)
        || CONTAINER_METHODS.contains(&name)
        || PASS_THROUGH.contains(&name)
        || UNWRAPPING.contains(&name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Type {
    /// A type of the tree inside this many containers.
    Known { symbol: Sym, layers: u8 },
    /// Certainly not a type of the tree.
    External,
    Unknown,
}

/// Where a type was written and what `Self` means there.
#[derive(Clone, Copy)]
pub(crate) struct Place {
    pub(crate) file: u32,
    pub(crate) scope: ScopeId,
    pub(crate) owner: Option<Sym>,
    /// The symbol around the text, which can hold local types.
    pub(crate) within: Option<Sym>,
}

pub(crate) struct Types<'g, 'm> {
    pub(crate) lookup: Lookup<'g>,
    pub(crate) members: &'m Members<'g>,
    /// Receivers of the file being linked; the same few are asked for again and again.
    memo: HashMap<(ExprId, Option<Sym>, Option<Sym>), Type>,
}

impl<'g, 'm> Types<'g, 'm> {
    pub(crate) fn new(lookup: Lookup<'g>, members: &'m Members<'g>) -> Self {
        Self { lookup, members, memo: HashMap::new() }
    }

    pub(crate) fn start_file(&mut self) {
        self.memo.clear();
    }

    pub(crate) fn of(&mut self, expression: ExprId, place: Place) -> Type {
        self.expression(expression, place, 0)
    }

    fn expression(&mut self, id: ExprId, place: Place, steps: u8) -> Type {
        if steps >= MAX_STEPS {
            return Type::Unknown;
        }
        let key = (id, place.owner, place.within);
        if let Some(&known) = self.memo.get(&key) {
            return known;
        }
        let facts = &self.members.files[place.file as usize].facts;
        let found = match facts.expressions[id as usize] {
            TypeExpr::Written(text) => self.written(facts.name(text), place, steps + 1),
            TypeExpr::Owner => match place.owner {
                Some(symbol) => Type::Known { symbol, layers: 0 },
                None => Type::Unknown,
            },
            TypeExpr::Field(base, name) => match self.expression(base, place, steps + 1) {
                Type::Known { symbol, .. } => self.member_type(symbol, facts.name(name), false, steps + 1),
                Type::External | Type::Unknown => Type::Unknown,
            },
            TypeExpr::Method(base, name) => {
                let name = facts.name(name);
                match self.expression(base, place, steps + 1) {
                    Type::Known { symbol, layers } => {
                        let same = if UNWRAPPING.contains(&name) {
                            Type::Known { symbol, layers: layers.saturating_sub(1) }
                        } else if PASS_THROUGH.contains(&name) {
                            Type::Known { symbol, layers }
                        } else {
                            Type::Unknown
                        };
                        if layers > 0 {
                            same
                        } else {
                            match self.member_type(symbol, name, true, steps + 1) {
                                Type::Unknown => same,
                                found => found,
                            }
                        }
                    }
                    other => other,
                }
            }
            TypeExpr::Call(path) => self.call_result(facts.name(path), place, steps + 1),
            TypeExpr::Named(path) => self.named_value(facts.name(path), place, steps + 1),
        };
        // `place` of another file never reaches here, so the memo stays within one file.
        self.memo.insert(key, found);
        found
    }

    fn place_of(&self, sym: Sym) -> Place {
        let file = self.members.file_of(sym);
        let facts = &self.members.files[file as usize].facts;
        let symbol = self.members.symbol(sym);
        Place {
            file,
            scope: self.lookup.scopes.scope_of(file, facts.name(symbol.module)),
            owner: self.members.owner_type.get(&sym).copied(),
            within: Some(sym),
        }
    }

    /// The type that a field holds or a method returns.
    fn member_type(&mut self, owner: Sym, name: &str, call: bool, steps: u8) -> Type {
        let named = self.members.named(owner, name);
        let same_use = named.iter().copied().find(|member| self.members.symbol(*member).kind.is_callable() == call);
        // A getter is a method that is read like a field.
        let member = same_use.or_else(|| named.first().copied().filter(|_| !call));
        match member {
            Some(member) => self.value_of(member, Some(owner), steps),
            None => Type::Unknown,
        }
    }

    /// The written type of a field or value, or the return type of a callable.
    /// `receiver` is the type it was reached through, which `Self` means for trait members.
    fn value_of(&mut self, sym: Sym, receiver: Option<Sym>, steps: u8) -> Type {
        let symbol = self.members.symbol(sym);
        let Some(written) = symbol.value_type else { return Type::Unknown };
        let mut place = self.place_of(sym);
        place.owner = receiver.or(place.owner);
        let text = self.members.files[place.file as usize].facts.name(written);
        self.written(text, place, steps + 1)
    }

    fn call_result(&mut self, path: &str, place: Place, steps: u8) -> Type {
        let parts = segments(path);
        let targets = self.resolve(&parts, place);
        for target in &targets {
            let Target::Symbol(sym) = *target else { continue };
            let symbol = self.members.symbol(sym);
            match symbol.kind {
                SymbolKind::Function | SymbolKind::Method => {
                    let receiver = self.members.owner_type.get(&sym).copied();
                    return self.value_of(sym, receiver, steps);
                }
                SymbolKind::Variant => {
                    return match self.members.owner_type.get(&sym) {
                        Some(&symbol) => Type::Known { symbol, layers: 0 },
                        None => Type::Unknown,
                    };
                }
                kind if kind.is_type() => return Type::Known { symbol: sym, layers: 0 },
                _ => {}
            }
        }
        // A derived or macro-made constructor of a known type: `Settings::default()`.
        if let [owner @ .., _] = parts.as_slice()
            && !owner.is_empty()
        {
            for target in self.resolve(owner, place) {
                if let Target::Symbol(symbol) = target
                    && self.members.symbol(symbol).kind.is_type()
                {
                    return Type::Known { symbol, layers: 0 };
                }
            }
            if targets.is_empty() && owner.last().is_some_and(|name| name.starts_with(char::is_uppercase)) {
                return Type::External;
            }
        }
        Type::Unknown
    }

    fn named_value(&mut self, path: &str, place: Place, steps: u8) -> Type {
        for target in self.resolve(&segments(path), place) {
            let Target::Symbol(sym) = target else { continue };
            let kind = self.members.symbol(sym).kind;
            return match kind {
                SymbolKind::Variant => match self.members.owner_type.get(&sym) {
                    Some(&symbol) => Type::Known { symbol, layers: 0 },
                    None => Type::Unknown,
                },
                // An object whose members are declared in place is its own type.
                _ if kind.is_type() || self.members.has_members(sym) => {
                    Type::Known { symbol: sym, layers: 0 }
                }
                _ => self.value_of(sym, None, steps),
            };
        }
        Type::Unknown
    }

    /// Follow a path, with `Self` standing for the surrounding type.
    pub(crate) fn resolve(&mut self, path: &[&str], place: Place) -> Vec<Target> {
        let members = self.members;
        match path {
            ["Self" | "this" | "self" | "cls", rest @ ..] if place.owner.is_some() => {
                let Some(owner) = place.owner else { return Vec::new() };
                match rest {
                    [] => vec![Target::Symbol(owner)],
                    [name, ..] => members.named(owner, name).into_iter().map(Target::Symbol).collect(),
                }
            }
            [first, rest @ ..] => {
                let local = place.within.and_then(|within| members.nested_in(within, first));
                match (local, rest) {
                    (Some(local), []) => vec![Target::Symbol(local)],
                    (Some(local), [name, ..]) => members.named(local, name).into_iter().map(Target::Symbol).collect(),
                    (None, _) => self.lookup.path(place.scope, path, members),
                }
            }
            [] => Vec::new(),
        }
    }

    /// The symbol behind a written type such as `&mut Option<Arc<dyn Store + Send>>`.
    fn written(&mut self, text: &str, place: Place, steps: u8) -> Type {
        if steps >= MAX_STEPS {
            return Type::Unknown;
        }
        let text = bare(text);
        if text.is_empty() {
            return Type::Unknown;
        }
        let alternatives = split_top(text, &['+', '|']);
        if alternatives.len() > 1 {
            let mut unknown = false;
            for part in alternatives {
                match self.written(part, place, steps + 1) {
                    known @ Type::Known { .. } => return known,
                    Type::Unknown => unknown = true,
                    Type::External => {}
                }
            }
            return if unknown { Type::Unknown } else { Type::External };
        }
        if let Some(element) = text.strip_suffix("[]") {
            return contained(self.written(element, place, steps + 1));
        }
        if let Some(inner) = text.strip_prefix('[').and_then(|inner| inner.strip_suffix(']')) {
            let element = split_top(inner, &[';']).first().copied().unwrap_or(inner);
            return contained(self.written(element, place, steps + 1));
        }
        if text.starts_with('(') {
            let inner = text.trim_start_matches('(').trim_end_matches(')');
            return if text.contains(',') || inner.is_empty() {
                Type::Unknown
            } else {
                self.written(inner, place, steps + 1)
            };
        }
        let (head, arguments) = split_arguments(text);
        let mut held = Vec::new();
        let name = head.rsplit([':', '.']).next().unwrap_or(head);
        if !arguments.is_empty() {
            let mut arguments = split_top(arguments, &[',']);
            // `MutexGuard<'_, State>` holds a State. A quoted Python name ends with its quote.
            arguments.retain(|argument| !argument.starts_with('\'') || argument.ends_with('\''));
            let inner = if MAPS.contains(&name) { arguments.get(1) } else { arguments.first() };
            let contains = CONTAINERS.contains(&name) || MAPS.contains(&name);
            let passes = contains || TRANSPARENT.contains(&name);
            // `impl Future<Output = Store>` and `impl Iterator<Item = Store>`.
            let named = arguments.iter().find_map(|argument| {
                let (key, value) = argument.split_once('=')?;
                matches!(key.trim(), "Output" | "Item").then_some(value)
            });
            if let Some(inner) = named.or(inner.copied().filter(|_| passes)) {
                let found = self.written(inner, place, steps + 1);
                return if contains || head.ends_with("Iterator") { contained(found) } else { found };
            }
            held = arguments;
        }
        let targets = self.resolve(&segments(head), place);
        for target in &targets {
            let Target::Symbol(sym) = *target else { continue };
            let symbol = self.members.symbol(sym);
            if symbol.kind == SymbolKind::TypeAlias && symbol.value_type.is_some() {
                match self.value_of(sym, None, steps + 1) {
                    known @ Type::Known { .. } => return known,
                    // A structural alias can own members itself.
                    _ if self.members.has_members(sym) => return Type::Known { symbol: sym, layers: 0 },
                    other => return other,
                }
            }
            // The fields of a struct variant belong to the variant.
            if symbol.kind.is_type() || symbol.kind == SymbolKind::Variant {
                return Type::Known { symbol: sym, layers: 0 };
            }
        }
        // `use tokio::sync::Mutex as AsyncMutex`: an unknown generic type still holds its argument.
        for argument in held {
            if let known @ Type::Known { .. } = self.written(argument, place, steps + 1) {
                return contained(known);
            }
        }
        // A short capitalised name is usually a type parameter without bounds.
        let parameter = name.len() <= 2 && name.starts_with(char::is_uppercase);
        if parameter || head == "any" || head == "unknown" || head == "Any" { Type::Unknown } else { Type::External }
    }
}

fn contained(found: Type) -> Type {
    match found {
        Type::Known { symbol, layers } => Type::Known { symbol, layers: layers.saturating_add(1) },
        other => other,
    }
}

/// Strip references, lifetimes, `mut`, `dyn`, `impl` and quotes.
fn bare(text: &str) -> &str {
    let mut text = text.trim().trim_matches(['"', '\'']);
    loop {
        let shorter = text.trim_start_matches(['&', '*', '?', ' ']);
        let shorter = ["mut ", "const ", "dyn ", "impl ", "readonly ", "unsafe ", "async "]
            .iter()
            .fold(shorter, |rest, word| rest.strip_prefix(word).unwrap_or(rest));
        let shorter = match shorter.strip_prefix('\'') {
            Some(rest) => rest.split_once(' ').map_or("", |(_, rest)| rest),
            None => shorter,
        };
        if shorter.len() == text.len() {
            return text.trim_end();
        }
        text = shorter;
    }
}

/// Split at separators that are not inside brackets.
fn split_top<'t>(text: &'t str, separators: &[char]) -> Vec<&'t str> {
    let mut parts = Vec::new();
    let mut depth = 0_i32;
    let mut start = 0;
    let mut previous = ' ';
    for (index, ch) in text.char_indices() {
        match ch {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' if matches!(previous, '-' | '=') => {}
            '>' | ')' | ']' | '}' => depth -= 1,
            _ if depth == 0 && separators.contains(&ch) => {
                parts.push(text[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
        previous = ch;
    }
    parts.push(text[start..].trim());
    parts.retain(|part| !part.is_empty());
    parts
}

/// `Name<A, B>` or `Name[A, B]` as its head and the text between the brackets.
fn split_arguments(text: &str) -> (&str, &str) {
    let Some(open) = text.find(['<', '[']) else {
        // A callable or object type has no name to look up.
        return (text.split(['(', '{', ' ']).next().unwrap_or(text), "");
    };
    let close = text.rfind(['>', ']']).filter(|close| *close > open).unwrap_or(text.len());
    (text[..open].trim_end_matches("::").trim(), &text[open + 1..close])
}

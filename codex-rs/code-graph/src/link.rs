//! Turns the references of all files into edges between symbols.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use crate::facts::NameId;
use crate::facts::Reference;
use crate::facts::ReferenceKind;
use crate::facts::SymbolKind;
use crate::focus::Focus;
use crate::graph::Confidence;
use crate::graph::Edge;
use crate::graph::Family;
use crate::graph::File;
use crate::graph::Graph;
use crate::graph::LinkTotals;
use crate::graph::Sym;
use crate::members::Members;
use crate::packages::Package;
use crate::scopes::Lookup;
use crate::scopes::Scopes;
use crate::scopes::Target;
use crate::scopes::segments;
use crate::types::Place;
use crate::types::Type;
use crate::types::Types;
use crate::types::is_common_method;

/// Above this many same-named members, a name alone says too little to draw edges.
const MAX_CANDIDATES: usize = 6;

/// Files linked per step of a worker.
const FILES_PER_STEP: usize = 8;

/// Deep type expressions recurse, and the default stack of a thread is small.
pub(crate) const WORKER_STACK_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Linked {
    edges: Vec<Edge>,
    unlinked: Vec<(u32, u32)>,
    imported: Vec<(Sym, u32, u32)>,
    totals: LinkTotals,
}

enum Link {
    To(Vec<Sym>, Confidence),
    /// The name exists in the tree, but this use could not be tied to it.
    Unlinked,
    External,
}

/// Names of the whole tree, for references that no scope explains.
struct Names {
    by_name: HashMap<Box<str>, Vec<Sym>>,
    /// PowerShell functions by lowercase name.
    powershell: HashMap<String, Vec<Sym>>,
}

/// With `names`, only references and imports that can mean one of them become edges; symbols
/// and their relations are complete either way. `None` when the call was cancelled.
pub(crate) fn link(
    mut files: Vec<File>,
    packages: Vec<Package>,
    names: Option<&HashSet<String>>,
    cancelled: &AtomicBool,
) -> Option<Graph> {
    let focus = names.map(|names| Focus::new(names, &files));
    let mut file_of = Vec::new();
    for (index, file) in files.iter_mut().enumerate() {
        file.first_symbol = file_of.len() as Sym;
        file_of.resize(file_of.len() + file.facts.symbols.len(), index as u32);
    }
    let (scopes, modules) = Scopes::build(&files, &packages);
    let names = Names::new(&files, focus.as_ref());
    let members = Members::build(&files, &file_of, &scopes);
    let next = AtomicUsize::new(0);
    let workers = crate::workers();
    let linked = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(scope, || {
                        let types = Types::new(Lookup::new(&scopes, &files), &members);
                        let mut linker = Linker { types, members: &members, names: &names, out: Linked::default() };
                        loop {
                            let start = next.fetch_add(FILES_PER_STEP, Ordering::Relaxed);
                            if start >= files.len() || cancelled.load(Ordering::Relaxed) {
                                break;
                            }
                            for file in start..files.len().min(start + FILES_PER_STEP) {
                                linker.file(file as u32, focus.as_ref());
                            }
                        }
                        linker.out
                    })
                    .ok()
            })
            .collect();
        handles.into_iter().filter_map(|handle| handle.join().ok()).collect::<Vec<_>>()
    });
    if cancelled.load(Ordering::Relaxed) {
        return None;
    }
    let contracts = members.contracts();
    let owner_type = members.owner_type;
    let by_owner = members.by_owner;

    for (file, module) in files.iter_mut().zip(modules) {
        file.module = module.name.into();
        file.test |= module.test;
    }
    let mut totals = LinkTotals::default();
    let mut edges = Vec::new();
    let mut unlinked: HashMap<Box<str>, Vec<(u32, u32)>> = HashMap::new();
    let mut imported_at: HashMap<Sym, Vec<(u32, u32)>> = HashMap::new();
    for part in linked {
        totals.resolved += part.totals.resolved;
        totals.candidate += part.totals.candidate;
        totals.unlinked += part.totals.unlinked;
        totals.external += part.totals.external;
        edges.extend(part.edges);
        for (file, reference) in part.unlinked {
            let facts = &files[file as usize].facts;
            let name = facts.name(facts.references[reference as usize].name);
            unlinked.entry(name.into()).or_default().push((file, reference));
        }
        for (sym, file, line) in part.imported {
            imported_at.entry(sym).or_default().push((file, line));
        }
    }
    for sites in unlinked.values_mut().chain(imported_at.values_mut()) {
        sites.sort_unstable();
        sites.dedup();
    }
    let mut overridden_by: HashMap<Sym, Vec<Sym>> = HashMap::new();
    for (&member, &base) in &contracts.overrides {
        overridden_by.entry(base).or_default().push(member);
    }
    for members in overridden_by.values_mut() {
        members.sort_unstable();
    }
    let count = file_of.len();
    edges.sort_unstable_by_key(|edge| (edge.to, edge.file, edge.reference));
    let incoming_start = starts(count, edges.iter().map(|edge| edge.to));
    let mut outgoing: Vec<(Sym, Edge)> = edges
        .iter()
        .filter_map(|&edge| {
            let file = &files[edge.file as usize];
            let scope = file.facts.references[edge.reference as usize].scope?;
            Some((file.first_symbol + scope, edge))
        })
        .collect();
    outgoing.sort_unstable_by_key(|(from, edge)| (*from, edge.file, edge.reference, edge.to));
    let outgoing_start = starts(count, outgoing.iter().map(|(from, _)| *from));
    Some(Graph {
        files,
        packages,
        totals,
        by_name: names.by_name,
        file_of,
        incoming: edges,
        incoming_start,
        outgoing: outgoing.into_iter().map(|(_, edge)| edge).collect(),
        outgoing_start,
        overrides: contracts.overrides,
        overridden_by,
        owner_type,
        members: by_owner,
        unlinked,
        external_contract: contracts.external,
        imported_at,
    })
}

/// Where the run of each key starts in a list sorted by that key.
fn starts(count: usize, keys: impl Iterator<Item = Sym>) -> Vec<u32> {
    let mut starts = vec![0_u32; count + 1];
    for key in keys {
        starts[key as usize + 1] += 1;
    }
    for index in 0..count {
        starts[index + 1] += starts[index];
    }
    starts
}

impl Names {
    fn new(files: &[File], focus: Option<&Focus>) -> Self {
        let mut by_name: HashMap<Box<str>, Vec<Sym>> = HashMap::new();
        let mut powershell: HashMap<String, Vec<Sym>> = HashMap::new();
        for file in files {
            for (local, symbol) in file.facts.symbols.iter().enumerate() {
                let sym = file.first_symbol + local as Sym;
                let name = file.facts.name(symbol.name);
                if focus.is_some_and(|focus| !focus.has(name, file.family)) {
                    continue;
                }
                by_name.entry(name.into()).or_default().push(sym);
                if file.family == Family::PowerShell && symbol.owner.is_none() {
                    powershell.entry(name.to_lowercase()).or_default().push(sym);
                }
            }
        }
        Self { by_name, powershell }
    }
}

struct Linker<'g, 'm> {
    types: Types<'g, 'm>,
    members: &'m Members<'g>,
    names: &'m Names,
    out: Linked,
}

/// Whether a symbol of this kind can be what a reference of that kind means.
fn fits(reference: ReferenceKind, symbol: SymbolKind, member: bool) -> bool {
    match reference {
        ReferenceKind::Call => {
            symbol.is_callable()
                || (!member && symbol.is_type())
                || matches!(
                    symbol,
                    SymbolKind::Variant | SymbolKind::Constant | SymbolKind::Variable | SymbolKind::Field
                )
        }
        ReferenceKind::Construct => {
            symbol.is_type()
                || matches!(symbol, SymbolKind::Variant | SymbolKind::Constant | SymbolKind::Function)
        }
        ReferenceKind::Macro => symbol.is_callable() || symbol == SymbolKind::Class,
        ReferenceKind::Type | ReferenceKind::Implement => symbol.is_type(),
        ReferenceKind::Value => !matches!(symbol, SymbolKind::Module | SymbolKind::Macro),
        ReferenceKind::Field => {
            matches!(symbol, SymbolKind::Field | SymbolKind::Method | SymbolKind::Variant | SymbolKind::Constant)
        }
        ReferenceKind::Write => {
            matches!(symbol, SymbolKind::Field | SymbolKind::Constant | SymbolKind::Variable)
        }
    }
}

impl<'g> Linker<'g, '_> {
    fn file(&mut self, index: u32, focus: Option<&Focus>) {
        self.types.start_file();
        let file = &self.members.files[index as usize];
        let wanted = match focus {
            Some(focus) => match focus.of_file(file) {
                Some(wanted) => Some(wanted),
                None => return,
            },
            None => None,
        };
        let skipped = |name: NameId| wanted.as_ref().is_some_and(|wanted| !wanted.has(name));
        for position in 0..file.facts.imports.len() {
            let import = &file.facts.imports[position];
            if skipped(import.alias) && skipped(import.source) && import.item.is_none_or(skipped) {
                continue;
            }
            let scope = self.types.lookup.scopes.scope_of(index, file.facts.name(import.module));
            for target in self.types.lookup.import_targets(scope, index, position as u32, self.members) {
                if let Target::Symbol(sym) = target {
                    self.out.imported.push((sym, index, import.line));
                }
            }
        }
        for (position, reference) in file.facts.references.iter().enumerate() {
            if skipped(reference.name) && reference.qualifier.is_none_or(skipped) {
                continue;
            }
            let position = position as u32;
            let place = self.place(index, file, reference);
            match self.reference(file, index, reference, place) {
                Link::To(targets, confidence) => {
                    match confidence {
                        Confidence::Resolved => self.out.totals.resolved += 1,
                        Confidence::Candidate => self.out.totals.candidate += 1,
                    }
                    self.out.edges.extend(
                        targets.into_iter().map(|to| Edge { file: index, reference: position, to, confidence }),
                    );
                }
                Link::Unlinked => {
                    self.out.totals.unlinked += 1;
                    self.out.unlinked.push((index, position));
                }
                Link::External => self.out.totals.external += 1,
            }
            self.qualifier_type(file, index, position, reference, place);
        }
    }

    fn place(&self, index: u32, file: &File, reference: &Reference) -> Place {
        let facts = &file.facts;
        let mut owner = None;
        let mut module = "";
        if let Some(scope) = reference.scope {
            module = facts.name(facts.symbols[scope as usize].module);
            let mut current = Some(scope);
            while let Some(id) = current {
                let sym = file.first_symbol + id;
                let symbol = &facts.symbols[id as usize];
                if symbol.kind.is_type() {
                    owner = Some(sym);
                } else {
                    owner = self.members.owner_type.get(&sym).copied();
                }
                if owner.is_some() {
                    break;
                }
                current = symbol.parent;
            }
        }
        let within = reference.scope.map(|scope| file.first_symbol + scope);
        Place { file: index, scope: self.types.lookup.scopes.scope_of(index, module), owner, within }
    }

    /// `Store::open()` also uses `Store`.
    fn qualifier_type(&mut self, file: &File, index: u32, position: u32, reference: &Reference, place: Place) {
        let Some(qualifier) = reference.qualifier else { return };
        let path = segments(file.facts.name(qualifier));
        if path.is_empty() || path == ["Self"] {
            return;
        }
        for target in self.types.resolve(&path, place) {
            if let Target::Symbol(to) = target
                && self.members.symbol(to).kind.is_type()
            {
                self.out.edges.push(Edge { file: index, reference: position, to, confidence: Confidence::Resolved });
            }
        }
    }

    fn reference(&mut self, file: &File, index: u32, reference: &Reference, place: Place) -> Link {
        let name = file.facts.name(reference.name);
        if let Some(receiver) = reference.receiver
            && reference.kind != ReferenceKind::Implement
        {
            return self.member(file, name, reference, self.names.by_name.get(name), receiver, place);
        }
        if let Some(qualifier) = reference.qualifier {
            let mut path = segments(file.facts.name(qualifier));
            path.push(name);
            let found = self.types.resolve(&path, place);
            let found = self.default_exports(file, found);
            let found = self.fitting(found, reference, file.family == Family::Rust);
            if !found.is_empty() {
                return Link::To(found, Confidence::Resolved);
            }
            // `#[macro_export]` lifts a macro to the root of its crate.
            if reference.kind == ReferenceKind::Macro && file.family == Family::Rust {
                return self.by_name_alone(file, index, name, reference);
            }
            // A path that starts outside the tree cannot name one of its symbols.
            let within = !self.types.resolve(&path[..1], place).is_empty();
            return if within && self.names.by_name.contains_key(name) { Link::Unlinked } else { Link::External };
        }
        let found = self.types.resolve(&[name], place);
        let found = self.default_exports(file, found);
        let found = self.fitting(found, reference, file.family == Family::Rust);
        if !found.is_empty() {
            return Link::To(found, Confidence::Resolved);
        }
        self.by_name_alone(file, index, name, reference)
    }

    /// `const Store = require("./store")` names a module; `new Store()` means its default export.
    fn default_exports(&mut self, file: &File, found: Vec<Target>) -> Vec<Target> {
        if file.family != Family::JavaScript {
            return found;
        }
        let members = self.members;
        found
            .into_iter()
            .flat_map(|target| match target {
                Target::Module(id) => {
                    self.types.lookup.default_export(id, members).into_iter().map(Target::Symbol).collect()
                }
                Target::Symbol(_) => vec![target],
            })
            .collect()
    }

    fn fitting(&self, targets: Vec<Target>, reference: &Reference, rust: bool) -> Vec<Sym> {
        let mut found: Vec<Sym> = targets
            .into_iter()
            .filter_map(|target| match target {
                Target::Symbol(sym) => Some(sym),
                Target::Module(_) => None,
            })
            .filter(|sym| {
                let kind = self.members.symbol(*sym).kind;
                // `name!` and a function called `name` are different things in Rust.
                let other_namespace = rust && reference.kind == ReferenceKind::Macro && kind != SymbolKind::Macro;
                fits(reference.kind, kind, false) && !other_namespace
            })
            .collect();
        found.sort_unstable();
        found.dedup();
        found
    }

    fn member(
        &mut self,
        file: &File,
        name: &str,
        reference: &Reference,
        same_name: Option<&Vec<Sym>>,
        receiver: u32,
        place: Place,
    ) -> Link {
        let Some(same_name) = same_name else { return Link::External };
        match self.types.of(receiver, place) {
            Type::Known { symbol, layers } => {
                // `stores.len()` asks the list, not the store.
                if layers > 0 && reference.kind == ReferenceKind::Call && is_common_method(name) {
                    return Link::External;
                }
                let mut found = self.members.named(symbol, name);
                found.retain(|member| fits(reference.kind, self.members.symbol(*member).kind, true));
                if found.len() > 1
                    && let Some(count) = reference.arguments
                {
                    let accepts = |member: &Sym| {
                        self.members.symbol(*member).arity.is_none_or(|arity| arity.accepts(count))
                    };
                    if found.iter().any(accepts) {
                        found.retain(accepts);
                    }
                }
                if found.is_empty() { Link::Unlinked } else { Link::To(found, Confidence::Resolved) }
            }
            found @ (Type::External | Type::Unknown) => {
                let external = found == Type::External;
                if is_common_method(name) {
                    return if external { Link::External } else { Link::Unlinked };
                }
                let found: Vec<Sym> = same_name
                    .iter()
                    .copied()
                    .filter(|sym| {
                        let symbol = self.members.symbol(*sym);
                        // A trait of the tree can add methods to a type from outside.
                        let extends = self.members.owner_type.get(sym).is_none_or(|owner| {
                            self.members.symbol(*owner).kind == SymbolKind::Trait
                        });
                        symbol.owner.is_some()
                            && symbol.implements.is_none()
                            && (!external || extends)
                            && self.members.files[self.members.file_of(*sym) as usize].family == file.family
                            && fits(reference.kind, symbol.kind, true)
                            && reference.arguments.is_none_or(|count| {
                                symbol.arity.is_none_or(|arity| arity.accepts(count))
                            })
                            && (reference.kind != ReferenceKind::Call
                                || symbol.takes_receiver
                                || file.family != Family::Rust)
                    })
                    .take(MAX_CANDIDATES + 1)
                    .collect();
                if external && found.is_empty() {
                    Link::External
                } else if found.is_empty() || found.len() > MAX_CANDIDATES {
                    Link::Unlinked
                } else {
                    Link::To(found, Confidence::Candidate)
                }
            }
        }
    }

    /// What is left when no scope knows the name.
    fn by_name_alone(&self, file: &File, index: u32, name: &str, reference: &Reference) -> Link {
        if file.family == Family::PowerShell {
            let Some(found) = self.names.powershell.get(&name.to_lowercase()) else { return Link::External };
            let here: Vec<Sym> =
                found.iter().copied().filter(|sym| self.members.file_of(*sym) == index).collect();
            return match (here.is_empty(), found.len()) {
                (false, _) => Link::To(here, Confidence::Resolved),
                (true, 1..=MAX_CANDIDATES) => Link::To(found.clone(), Confidence::Candidate),
                _ => Link::Unlinked,
            };
        }
        let Some(same_name) = self.names.by_name.get(name) else { return Link::External };
        let package = self.members.files[index as usize].package;
        let found: Vec<Sym> = same_name
            .iter()
            .copied()
            .filter(|sym| {
                let symbol = self.members.symbol(*sym);
                let other = &self.members.files[self.members.file_of(*sym) as usize];
                other.family == file.family
                    && match file.family {
                        // `macro_rules!` names follow the order of the text, not scopes.
                        Family::Rust => {
                            reference.kind == ReferenceKind::Macro
                                && symbol.kind == SymbolKind::Macro
                                && (other.package == package
                                    || symbol.visibility == crate::facts::Visibility::Public)
                        }
                        // Scripts that are joined or loaded together share their globals.
                        Family::JavaScript => {
                            symbol.parent.is_none()
                                && symbol.owner.is_none()
                                && fits(reference.kind, symbol.kind, false)
                        }
                        Family::Python | Family::PowerShell => false,
                    }
            })
            .take(MAX_CANDIDATES + 1)
            .collect();
        match (file.family, found.len()) {
            (Family::Rust | Family::Python, 0) => Link::External,
            (_, 0) => Link::Unlinked,
            (_, count) if count > MAX_CANDIDATES => Link::Unlinked,
            (Family::Rust, 1) => Link::To(found, Confidence::Resolved),
            _ => Link::To(found, Confidence::Candidate),
        }
    }
}

//! Ties members to their types, and types to the traits and base classes they build on.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::facts::ReferenceKind;
use crate::facts::Symbol;
use crate::facts::SymbolKind;
use crate::facts::TypeExpr;
use crate::graph::File;
use crate::graph::Sym;
use crate::scopes::Lookup;
use crate::scopes::MemberIndex;
use crate::scopes::ScopeId;
use crate::scopes::Scopes;
use crate::scopes::Target;
use crate::scopes::segments;

/// Longest chain of base types that a member is looked up through.
const MAX_BASES: u8 = 8;

pub(crate) struct Members<'g> {
    pub(crate) files: &'g [File],
    scopes: &'g Scopes<'g>,
    file_of: &'g [u32],
    pub(crate) owner_type: HashMap<Sym, Sym>,
    pub(crate) by_owner: HashMap<Sym, Vec<Sym>>,
    bases: HashMap<Sym, Vec<Sym>>,
    /// Types that build on a trait or class from outside the tree.
    external_bases: HashSet<Sym>,
    /// Items declared inside a function or another item that is no module.
    nested: HashMap<Sym, Vec<Sym>>,
}

/// What members implement, for the finished graph.
pub(crate) struct Contracts {
    pub(crate) overrides: HashMap<Sym, Sym>,
    pub(crate) external: HashSet<Sym>,
}

impl<'g> Members<'g> {
    pub(crate) fn build(files: &'g [File], file_of: &'g [u32], scopes: &'g Scopes<'g>) -> Self {
        let mut members = Self {
            files,
            scopes,
            file_of,
            owner_type: HashMap::new(),
            by_owner: HashMap::new(),
            bases: HashMap::new(),
            external_bases: HashSet::new(),
            nested: HashMap::new(),
        };
        for file in files {
            for (local, symbol) in file.facts.symbols.iter().enumerate() {
                let Some(parent) = symbol.parent.filter(|_| symbol.owner.is_none()) else { continue };
                if file.facts.symbols[parent as usize].kind != SymbolKind::Module {
                    let parent = file.first_symbol + parent;
                    members.nested.entry(parent).or_default().push(file.first_symbol + local as Sym);
                }
            }
        }
        let mut lookup = Lookup::new(scopes, files);
        members.find_owners(&mut lookup);
        members.find_bases(&mut lookup);
        members
    }

    pub(crate) fn symbol(&self, sym: Sym) -> &'g Symbol {
        let file = &self.files[self.file_of[sym as usize] as usize];
        &file.facts.symbols[(sym - file.first_symbol) as usize]
    }

    pub(crate) fn file_of(&self, sym: Sym) -> u32 {
        self.file_of[sym as usize]
    }

    fn name(&self, sym: Sym) -> &'g str {
        self.files[self.file_of(sym) as usize].facts.name(self.symbol(sym).name)
    }

    pub(crate) fn has_members(&self, sym: Sym) -> bool {
        self.by_owner.contains_key(&sym)
    }

    fn find_owners(&mut self, lookup: &mut Lookup<'g>) {
        for (index, file) in self.files.iter().enumerate() {
            let facts = &file.facts;
            // Most members of a file share one or two owners.
            let mut known: HashMap<(u32, u32, Option<u32>), Option<Sym>> = HashMap::new();
            for (local, symbol) in facts.symbols.iter().enumerate() {
                let Some(owner) = symbol.owner else { continue };
                let parent = symbol.parent.map(|parent| &facts.symbols[parent as usize]);
                let found = match (symbol.parent, parent) {
                    (Some(id), Some(parent)) if parent.name == owner && parent.kind != SymbolKind::Module => {
                        Some(file.first_symbol + id)
                    }
                    _ => *known.entry((owner, symbol.module, symbol.parent)).or_insert_with(|| {
                        let scope = self.scopes.scope_of(index as u32, facts.name(symbol.module));
                        self.resolve_type(lookup, scope, facts.name(owner)).or_else(|| {
                            // A type declared inside the same function.
                            facts
                                .symbols
                                .iter()
                                .position(|other| other.name == owner && other.parent == symbol.parent && other.kind.is_type())
                                .map(|local| file.first_symbol + local as Sym)
                        })
                    }),
                };
                if let Some(owner) = found {
                    let sym = file.first_symbol + local as Sym;
                    self.owner_type.insert(sym, owner);
                    self.by_owner.entry(owner).or_default().push(sym);
                }
            }
        }
    }

    fn resolve_type(&self, lookup: &mut Lookup<'g>, scope: ScopeId, path: &str) -> Option<Sym> {
        lookup.path(scope, &segments(path), self).into_iter().find_map(|target| match target {
            Target::Symbol(sym) if self.symbol(sym).kind != SymbolKind::Module => Some(self.through_alias(lookup, sym)),
            Target::Symbol(_) | Target::Module(_) => None,
        })
    }

    /// `impl Alias { .. }` adds members to the aliased type.
    fn through_alias(&self, lookup: &mut Lookup<'g>, sym: Sym) -> Sym {
        let mut current = sym;
        for _ in 0..MAX_BASES {
            if self.symbol(current).kind != SymbolKind::TypeAlias {
                break;
            }
            let Some((target, scope)) = self.alias_target(current) else { break };
            let bare = target.split('<').next().unwrap_or_default();
            let next = lookup.path(scope, &segments(bare), self).into_iter().find_map(|target| match target {
                Target::Symbol(sym) if sym != current && self.symbol(sym).kind.is_type() => Some(sym),
                Target::Symbol(_) | Target::Module(_) => None,
            });
            match next {
                Some(next) => current = next,
                None => break,
            }
        }
        current
    }

    fn find_bases(&mut self, lookup: &mut Lookup<'g>) {
        for (index, file) in self.files.iter().enumerate() {
            let facts = &file.facts;
            for reference in &facts.references {
                if reference.kind != ReferenceKind::Implement {
                    continue;
                }
                let module = reference.scope.map_or("", |scope| facts.name(facts.symbols[scope as usize].module));
                let scope = self.scopes.scope_of(index as u32, module);
                // A Rust impl names its type; a class clause sits inside the class.
                let implementor = match reference.receiver.map(|id| facts.expressions[id as usize]) {
                    Some(TypeExpr::Written(name)) => self.resolve_type(lookup, scope, facts.name(name)),
                    _ => reference.scope.map(|local| file.first_symbol + local),
                };
                let Some(implementor) = implementor else { continue };
                let qualifier = reference.qualifier.map_or("", |qualifier| facts.name(qualifier));
                let base = format!("{qualifier}::{}", facts.name(reference.name));
                match self.resolve_type(lookup, scope, &base) {
                    Some(base) if base != implementor => self.bases.entry(implementor).or_default().push(base),
                    Some(_) => {}
                    None => {
                        self.external_bases.insert(implementor);
                    }
                }
            }
        }
    }

    /// An item with this name declared in one of the functions around `within`, innermost first.
    pub(crate) fn nested_in(&self, within: Sym, name: &str) -> Option<Sym> {
        let first = self.files[self.file_of(within) as usize].first_symbol;
        let mut current = Some(within);
        while let Some(sym) = current {
            let found = self.nested.get(&sym).into_iter().flatten().copied().find(|item| self.name(*item) == name);
            if found.is_some() {
                return found;
            }
            current = self.symbol(sym).parent.map(|parent| first + parent);
        }
        None
    }

    /// Members with this name on the type, else on its nearest bases.
    pub(crate) fn named(&self, owner: Sym, name: &str) -> Vec<Sym> {
        let mut level = vec![owner];
        let mut seen = HashSet::new();
        for _ in 0..MAX_BASES {
            let found: Vec<Sym> = level
                .iter()
                .filter_map(|owner| self.by_owner.get(owner))
                .flatten()
                .copied()
                .filter(|member| self.name(*member) == name)
                .collect();
            if !found.is_empty() {
                return found;
            }
            level = level
                .iter()
                .filter_map(|owner| self.bases.get(owner))
                .flatten()
                .copied()
                .filter(|base| seen.insert(*base))
                .collect();
            if level.is_empty() {
                break;
            }
        }
        Vec::new()
    }

    pub(crate) fn contracts(&self) -> Contracts {
        let mut lookup = Lookup::new(self.scopes, self.files);
        let mut contracts = Contracts { overrides: HashMap::new(), external: HashSet::new() };
        for (index, file) in self.files.iter().enumerate() {
            let facts = &file.facts;
            for (local, symbol) in facts.symbols.iter().enumerate() {
                let sym = file.first_symbol + local as Sym;
                if let Some(path) = symbol.implements {
                    let scope = self.scopes.scope_of(index as u32, facts.name(symbol.module));
                    match self.resolve_type(&mut lookup, scope, facts.name(path)) {
                        Some(base) => self.record_override(&mut contracts, sym, &[base]),
                        None => {
                            contracts.external.insert(sym);
                        }
                    }
                } else if symbol.kind == SymbolKind::Method
                    && let Some(owner) = self.owner_type.get(&sym)
                    && self.symbol(*owner).kind == SymbolKind::Class
                {
                    if self.external_bases.contains(owner) {
                        contracts.external.insert(sym);
                    }
                    let bases = self.bases.get(owner).map_or(&[][..], Vec::as_slice);
                    self.record_override(&mut contracts, sym, bases);
                }
            }
        }
        contracts
    }

    fn record_override(&self, contracts: &mut Contracts, member: Sym, bases: &[Sym]) {
        let name = self.name(member);
        let base = bases.iter().find_map(|base| self.named(*base, name).into_iter().find(|base| *base != member));
        if let Some(base) = base {
            contracts.overrides.insert(member, base);
        }
    }
}

impl MemberIndex for Members<'_> {
    fn members_named(&self, owner: Sym, name: &str) -> Vec<Sym> {
        self.named(owner, name)
    }

    fn alias_target(&self, alias: Sym) -> Option<(String, ScopeId)> {
        let symbol = self.symbol(alias);
        // A module-level value leads to the members of its type in the same way.
        if !matches!(symbol.kind, SymbolKind::TypeAlias | SymbolKind::Constant | SymbolKind::Variable) {
            return None;
        }
        let file = self.file_of(alias);
        let facts = &self.files[file as usize].facts;
        let target = facts.name(symbol.value_type?);
        Some((target.to_owned(), self.scopes.scope_of(file, facts.name(symbol.module))))
    }
}

//! Owns what the macros of a workspace can add to the code that calls them.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::facts::DefinedMacro;
use crate::facts::MacroCall;
use crate::facts::Name;
use crate::facts::Scope;
use crate::modules::Modules;
use crate::syntax::ITEM_WORDS;
use crate::syntax::STATIC_MACROS;
use crate::syntax::VALUE_MACROS;

pub(crate) struct WorkspaceMacros<'a> {
    defined: HashMap<&'a str, Vec<&'a DefinedMacro>>,
    /// Those whose text, with all that it calls, holds no item.
    harmless: HashSet<&'a str>,
    /// Those whose text is known with all that it calls.
    transparent: HashSet<&'a str>,
    /// The workspace defines a macro under a name that usually stands for a value.
    pub(crate) has_own_value_macros: bool,
    crates: Vec<CrateMacros<'a>>,
}

/// What the macros of one crate can add to it.
#[derive(Default)]
struct CrateMacros<'a> {
    exported: HashSet<&'a str>,
    /// One of them can define others at the root.
    can_export: bool,
    /// The types that a macro here can write implementations for.
    types: HashSet<&'a str>,
    /// Code from elsewhere stands among its items.
    includes: bool,
}

impl<'a> WorkspaceMacros<'a> {
    pub(crate) fn new(modules: &'a Modules) -> Self {
        let mut defined = HashMap::<&str, Vec<&DefinedMacro>>::new();
        for definition in modules.files.iter().flat_map(|file| &file.facts.macros.defined) {
            defined.entry(&definition.name).or_default().push(definition);
        }
        let usual = || VALUE_MACROS.iter().copied().filter(|name| !defined.contains_key(name));
        // A macro is harmless if every one of that name is, with all that it calls.
        let harmless = settle(&defined, usual().collect(), |definition| !definition.declares);
        let transparent = settle(&defined, usual().chain(STATIC_MACROS.iter().copied()).collect(), |_| true);
        let silent = settle(&defined, usual().chain(STATIC_MACROS.iter().copied()).collect(), |definition| !definition.exports);
        let mut crates = Vec::new();
        crates.resize_with(modules.crates.len(), CrateMacros::default);
        for module in &modules.modules {
            let (owner, facts) = (&mut crates[module.owner as usize], &modules.files[module.file as usize].facts.macros);
            owner.exported.extend(facts.exported.iter().map(|name| &**name));
            owner.can_export |= facts.called_for_items.iter().any(|name| !silent.contains(&**name));
            owner.includes |= facts.called_for_items.contains("include");
            owner.types.extend(facts.types.iter().map(|name| &**name));
        }
        let has_own_value_macros = VALUE_MACROS.iter().any(|name| defined.contains_key(name));
        Self { defined, harmless, transparent, has_own_value_macros, crates }
    }

    /// Whether a scope can hold this name although its text does not show it.
    pub(crate) fn can_hold(&self, scope: &Scope, name: &str) -> bool {
        scope.is_open || scope.calls.iter().any(|call| self.can_declare(call, name))
    }

    fn can_declare(&self, call: &MacroCall, name: &str) -> bool {
        let is_defined = self.defined.contains_key(&*call.name);
        if VALUE_MACROS.contains(&&*call.name) {
            return is_defined || call.is_item;
        }
        if !self.transparent.contains(&*call.name) {
            return true;
        }
        let is_given_item = ITEM_WORDS.iter().any(|word| call.words.contains(*word));
        if !call.is_item && !is_given_item && self.harmless.contains(&*call.name) {
            return false;
        }
        // Rules can only repeat names that they are given or that their text has.
        call.words.contains(name) || self.defined.get_key_value(&*call.name).is_some_and(|(call, _)| self.writes(call, name, &mut Vec::new()))
    }

    /// Whether the text of a macro, or of one that it calls, has the word.
    fn writes(&self, name: &'a str, word: &str, seen: &mut Vec<&'a str>) -> bool {
        if seen.contains(&name) {
            return false;
        }
        seen.push(name);
        self.defined.get(name).into_iter().flatten().any(|definition| {
            definition.words.contains(word) || definition.calls.iter().any(|call| self.writes(call, word, seen))
        })
    }

    /// Whether a macro can have put the name at the root of the crate.
    pub(crate) fn exports(&self, owner: u32, name: &str) -> bool {
        self.crates[owner as usize].exported.contains(name)
    }

    /// Whether some macro could have put any name there.
    pub(crate) fn can_export(&self, owner: u32) -> bool {
        self.crates[owner as usize].can_export
    }

    /// Whether code that the text does not show can implement traits for a type of the crate.
    pub(crate) fn can_implement(&self, owner: u32, name: &Name) -> bool {
        let owner = &self.crates[owner as usize];
        self.has_own_value_macros || owner.includes || owner.types.contains(&**name)
    }
}

/// Add each defined macro whose definitions all pass, and call only names that are in the set.
fn settle<'a>(
    defined: &HashMap<&'a str, Vec<&'a DefinedMacro>>, mut set: HashSet<&'a str>, passes: impl Fn(&DefinedMacro) -> bool,
) -> HashSet<&'a str> {
    loop {
        let is_settled = |name: &str| set.contains(name);
        let more = defined.iter().filter(|(name, definitions)| {
            !is_settled(name) && definitions.iter().all(|definition| {
                passes(definition) && definition.calls.iter().all(|call| is_settled(call) || **call == ***name)
            })
        }).map(|(name, _)| *name).collect::<Vec<_>>();
        if more.is_empty() {
            return set;
        }
        set.extend(more);
    }
}

//! Owns what is known about a type by its name alone: its other names, and whether it has values.

use std::collections::HashMap;
use std::collections::HashSet;

use crate::facts::Item;
use crate::facts::Name;
use crate::facts::Shape;
use crate::modules::Modules;

/// Types from outside that have values, whatever the types inside are.
const INHABITED: &[&str] = &[
    "BTreeMap", "BTreeSet", "Duration", "HashMap", "HashSet", "Instant", "OsString", "Path", "PathBuf", "Option", "String",
    "SystemTime", "Uuid", "Value", "Vec", "VecDeque",
];
/// Types from outside that have values if the types inside do.
const HOLDING: &[&str] = &["Arc", "Box", "Cow", "Mutex", "Rc", "RefCell", "RwLock"];
const MAX_DEPTH: usize = 16;

pub(crate) struct Types<'a> {
    by_name: HashMap<&'a str, Vec<&'a Item>>,
    /// The names that stand for another type, by that type.
    called: HashMap<&'a str, Vec<&'a str>>,
    dereferenced: HashSet<&'a str>,
    /// One of these is only known by a name that leads nowhere.
    is_any_dereferenced: bool,
}

impl<'a> Types<'a> {
    pub(crate) fn new(modules: &'a Modules) -> Self {
        let facts = || modules.files.iter().map(|file| &*file.facts);
        let mut by_name = HashMap::<_, Vec<_>>::new();
        for item in facts().flat_map(|facts| &facts.scopes).flat_map(|scope| &scope.items).filter(|item| item.is_type) {
            by_name.entry(&*item.name).or_default().push(item);
        }
        let dereferenced = facts().flat_map(|facts| &facts.dereferenced).map(|name| &**name).collect::<HashSet<_>>();
        let mut called = HashMap::<_, Vec<_>>::new();
        let mut is_any_dereferenced = facts().any(|facts| facts.has_renamed_deref);
        for (alias, target) in facts().flat_map(|facts| &facts.aliases) {
            match target {
                Some(target) => called.entry(&**target).or_default().push(&**alias),
                None => is_any_dereferenced |= dereferenced.contains(&**alias),
            }
        }
        Self { by_name, called, dereferenced, is_any_dereferenced }
    }

    /// Whether the fields of another type can be reached through this one, or it cannot be told. `can_implement` says
    /// whether code that is not shown can implement traits for a type of this name.
    pub(crate) fn can_dereference(&self, name: &'a Name, can_implement: impl Fn(&Name) -> bool) -> bool {
        // The facts on macros only follow names that look like types.
        if self.is_any_dereferenced || !name.starts_with(char::is_uppercase) {
            return true;
        }
        let mut names = vec![&**name];
        let mut at = 0;
        while let Some(name) = names.get(at).copied() {
            if self.dereferenced.contains(name) || can_implement(&Name::from(name)) {
                return true;
            }
            let more = self.called.get(name).into_iter().flatten().filter(|alias| !names.contains(alias)).copied();
            let more = more.collect::<Vec<_>>();
            names.extend(more);
            at += 1;
        }
        false
    }

    /// Whether the workspace has a type of its own under one of these names.
    pub(crate) fn has_any(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.by_name.contains_key(name))
    }

    /// Whether all of these types are known to have values.
    pub(crate) fn have_values(&self, names: &[Name]) -> bool {
        self.all_have_values(names, &mut Vec::new())
    }

    fn all_have_values<'n>(&self, names: &'n [Name], around: &mut Vec<&'n str>) -> bool
    where
        'a: 'n,
    {
        names.iter().all(|name| {
            // A type that holds itself does so behind a pointer or a list, which can be empty.
            if around.contains(&&**name) {
                return true;
            }
            let Some(items) = self.by_name.get(&**name) else {
                return INHABITED.contains(&&**name) || HOLDING.contains(&&**name);
            };
            around.push(name);
            let is_known = around.len() < MAX_DEPTH && items.iter().all(|item| {
                !matches!(item.shape, Shape::Parameter) && self.all_have_values(&item.mentions, around)
            });
            around.pop();
            is_known
        })
    }
}

//! `oneOf` / `anyOf` branches that each require one property and fix it to their own string
//! `const`. Against an object only the branch holding the instance's value can pass, so that
//! branch alone decides.
use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use referencing::{Draft, List, Resolver, Uri, Vocabulary};
use serde_json::{Map, Value};

use crate::{compiler, Json, Node, Object};

// Both recursion depth and the total work of this optional analysis are bounded.
const MAX_DEPTH: usize = 16;
const MAX_WORK: usize = 4096;
const MIN_BRANCHES: usize = 3;

pub(crate) struct Discriminator<F: Json> {
    key: F::PreparedKey,
    branches: AHashMap<String, usize>,
}

impl<F: Json> Discriminator<F> {
    pub(crate) fn compile(ctx: &compiler::Context<F>, items: &[Value]) -> Option<Self> {
        // With two branches a dispatch saves at most one branch, about what the analysis costs.
        if !(MIN_BRANCHES..=MAX_WORK).contains(&items.len())
            || ctx.draft() == Draft::Unknown
            || !ctx.has_vocabulary(&Vocabulary::Validation)
            || !ctx.has_vocabulary(&Vocabulary::Applicator)
            || ["required", "properties", "const", "enum", "allOf", "$ref"]
                .iter()
                .any(|keyword| ctx.is_keyword_overridden(keyword))
        {
            return None;
        }
        let mut work = Work::new();
        let mut branches: Vec<AHashMap<&str, &str>> = Vec::new();
        for item in items {
            let mut pins = Pins::new(ctx.draft(), &mut work);
            let resolver = pins.in_subresource(ctx.resolver(), item)?;
            pins.collect(&resolver, item, 0)?;
            // Only keys the first branch pins can pin every branch.
            let wanted = branches.first();
            let values = pins.required_values(wanted)?;
            if values.is_empty() {
                return None;
            }
            branches.push(values);
        }
        let mut keys: Vec<&str> = branches.first()?.keys().copied().collect();
        keys.sort_unstable();
        'keys: for key in keys {
            let mut map = AHashMap::new();
            for (idx, values) in branches.iter().enumerate() {
                work.spend(1)?;
                let Some(&value) = values.get(key) else {
                    continue 'keys;
                };
                if map.insert(value, idx).is_some() {
                    continue 'keys;
                }
            }
            return Some(Discriminator {
                key: F::prepare_key(key),
                branches: map
                    .into_iter()
                    .map(|(value, idx)| (value.to_owned(), idx))
                    .collect(),
            });
        }
        None
    }

    #[inline]
    pub(crate) fn candidates(&self, instance: &F::Node<'_>) -> Candidates {
        // `required` and `properties` do not constrain anything but an object.
        let Some(object) = instance.as_object() else {
            return Candidates::All;
        };
        object
            .get(&self.key)
            .and_then(|value| value.as_string())
            .and_then(|value| self.branches.get(value.as_ref()).copied())
            .map_or(Candidates::None, Candidates::One)
    }
}

/// Narrows the branches of `oneOf` / `anyOf` that can accept an instance.
pub(crate) trait Dispatch<F: Json>: Send + Sync {
    fn candidates(&self, instance: &F::Node<'_>) -> Candidates;
}

/// Every branch stays a candidate; compiles down to the plain loop.
pub(crate) struct NoDispatch;

impl<F: Json> Dispatch<F> for NoDispatch {
    #[inline]
    fn candidates(&self, _: &F::Node<'_>) -> Candidates {
        Candidates::All
    }
}

impl<F: Json> Dispatch<F> for Discriminator<F> {
    #[inline]
    fn candidates(&self, instance: &F::Node<'_>) -> Candidates {
        Discriminator::candidates(self, instance)
    }
}

/// Which branches can accept an instance.
pub(crate) enum Candidates {
    All,
    One(usize),
    None,
}

struct Work(usize);

impl Work {
    fn new() -> Self {
        Work(MAX_WORK)
    }

    fn spend(&mut self, amount: usize) -> Option<()> {
        self.0 = self.0.checked_sub(amount)?;
        Some(())
    }
}

#[derive(Eq, Hash, PartialEq)]
struct SearchKey {
    schema: usize,
    base: Arc<Uri<String>>,
    scope: List<Uri<String>>,
}

impl SearchKey {
    fn new(schema: &Value, resolver: &Resolver<'_>) -> Self {
        Self {
            schema: std::ptr::from_ref(schema) as usize,
            base: resolver.base_uri(),
            scope: resolver.dynamic_scope(),
        }
    }
}

#[derive(Clone, Copy)]
enum Pin<'a> {
    Unknown,
    Known(&'a str),
}

enum Visit<T> {
    Active,
    Done(T),
}

/// What a branch provably requires. Only known draft and vocabulary semantics contribute,
/// and every schema is visited with the resource base used by the compiler. The memo tables
/// are local to one branch and one effective set of keyword semantics.
struct Pins<'a, 'work> {
    draft: Draft,
    work: &'work mut Work,
    required: AHashSet<&'a str>,
    properties: Vec<(&'a Map<String, Value>, Resolver<'a>)>,
    visited: AHashMap<SearchKey, Visit<()>>,
    values: AHashMap<SearchKey, Visit<Pin<'a>>>,
}

impl<'a, 'work> Pins<'a, 'work> {
    fn new(draft: Draft, work: &'work mut Work) -> Self {
        Self {
            draft,
            work,
            required: AHashSet::new(),
            properties: Vec::new(),
            visited: AHashMap::new(),
            values: AHashMap::new(),
        }
    }

    // The compiler enters inline subschemas, but a lookup already enters its target resource.
    fn in_subresource(&self, resolver: &Resolver<'a>, schema: &Value) -> Option<Resolver<'a>> {
        (self.draft.detect(schema) == self.draft)
            .then(|| resolver.in_subresource(self.draft.create_resource_ref(schema)))?
            .ok()
    }

    fn resolve(
        &self,
        resolver: &Resolver<'a>,
        reference: &str,
    ) -> Option<(&'a Value, Resolver<'a>)> {
        let (contents, resolver, draft) = resolver.lookup_static(reference).ok()?.into_inner();
        if draft != self.draft || draft.detect(contents) != draft {
            return None;
        }
        if draft >= Draft::Draft201909 {
            let root = resolver.lookup("#").ok()?;
            // A pointer can reach a subschema which does not repeat its resource's $schema.
            if draft.detect(root.contents()) != draft {
                return None;
            }
            let vocabularies = resolver.find_vocabularies(draft, contents);
            if !vocabularies.contains(&Vocabulary::Validation)
                || !vocabularies.contains(&Vocabulary::Applicator)
            {
                return None;
            }
        }
        Some((contents, resolver))
    }

    fn ignores_ref_siblings(&self) -> bool {
        matches!(self.draft, Draft::Draft4 | Draft::Draft6 | Draft::Draft7)
    }

    fn collect(&mut self, resolver: &Resolver<'a>, schema: &'a Value, depth: usize) -> Option<()> {
        self.work.spend(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        let Value::Object(map) = schema else {
            return Some(());
        };
        let key = SearchKey::new(schema, resolver);
        match self.visited.get(&key) {
            Some(Visit::Active) => return None,
            Some(Visit::Done(())) => return Some(()),
            None => self.visited.insert(key, Visit::Active),
        };
        self.collect_keywords(resolver, schema, map, depth)?;
        self.visited
            .insert(SearchKey::new(schema, resolver), Visit::Done(()));
        Some(())
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn collect_keywords(
        &mut self,
        resolver: &Resolver<'a>,
        schema: &'a Value,
        map: &'a Map<String, Value>,
        depth: usize,
    ) -> Option<()> {
        if let Some(Value::String(reference)) = map.get("$ref") {
            let (contents, resolver) = self.resolve(resolver, reference)?;
            if !std::ptr::eq(contents, schema) {
                self.collect(&resolver, contents, depth + 1)?;
            }
            if self.ignores_ref_siblings() {
                return Some(());
            }
        }
        if let Some(Value::Array(required)) = map.get("required") {
            self.work.spend(required.len())?;
            self.required
                .extend(required.iter().filter_map(Value::as_str));
        }
        if let Some(Value::Object(properties)) = map.get("properties") {
            self.properties.push((properties, resolver.clone()));
        }
        if let Some(Value::Array(all_of)) = map.get("allOf") {
            for item in all_of {
                let resolver = self.in_subresource(resolver, item)?;
                self.collect(&resolver, item, depth + 1)?;
            }
        }
        Some(())
    }

    /// Visit each properties map once, rather than searching every map for each required key.
    fn required_values(
        mut self,
        wanted: Option<&AHashMap<&str, &str>>,
    ) -> Option<AHashMap<&'a str, &'a str>> {
        let mut values = AHashMap::new();
        for (properties, resolver) in std::mem::take(&mut self.properties) {
            self.work.spend(properties.len())?;
            for (name, schema) in properties {
                let name = name.as_str();
                if !self.required.contains(name)
                    || wanted.is_some_and(|wanted| !wanted.contains_key(name))
                    || values.contains_key(name)
                {
                    continue;
                }
                let resolver = self.in_subresource(&resolver, schema)?;
                if let Pin::Known(value) = self.pinned_value(&resolver, schema, 0)? {
                    values.insert(name, value);
                }
            }
        }
        Some(values)
    }

    /// A successful search can still prove no pin. The outer None always abandons dispatch.
    fn pinned_value(
        &mut self,
        resolver: &Resolver<'a>,
        schema: &'a Value,
        depth: usize,
    ) -> Option<Pin<'a>> {
        self.work.spend(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        let Value::Object(map) = schema else {
            return Some(Pin::Unknown);
        };
        let key = SearchKey::new(schema, resolver);
        match self.values.get(&key) {
            Some(Visit::Active) => return None,
            Some(Visit::Done(value)) => return Some(*value),
            None => self.values.insert(key, Visit::Active),
        };
        let value = self.find_value(resolver, schema, map, depth)?;
        self.values
            .insert(SearchKey::new(schema, resolver), Visit::Done(value));
        Some(value)
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn find_value(
        &mut self,
        resolver: &Resolver<'a>,
        schema: &'a Value,
        map: &'a Map<String, Value>,
        depth: usize,
    ) -> Option<Pin<'a>> {
        if let Some(Value::String(reference)) = map.get("$ref") {
            let (contents, resolver) = self.resolve(resolver, reference)?;
            if !std::ptr::eq(contents, schema) {
                if let Pin::Known(value) = self.pinned_value(&resolver, contents, depth + 1)? {
                    return Some(Pin::Known(value));
                }
            }
            if self.ignores_ref_siblings() {
                return Some(Pin::Unknown);
            }
        }
        let constant = map.get("const").filter(|_| self.draft != Draft::Draft4);
        Some(match (constant, map.get("enum")) {
            (Some(Value::String(value)), _) => Pin::Known(value),
            (_, Some(Value::Array(values))) => match values.as_slice() {
                [Value::String(value)] => Pin::Known(value),
                _ => Pin::Unknown,
            },
            _ => Pin::Unknown,
        })
    }
}

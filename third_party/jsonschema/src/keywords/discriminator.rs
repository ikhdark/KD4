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
    values: AHashMap<SearchKey, Visit<Option<&'a str>>>,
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
        let (contents, resolver, draft) = resolver.lookup(reference).ok()?.into_inner();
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
                if let Some(value) = self.pinned_value(&resolver, schema, 0)? {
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
    ) -> Option<Option<&'a str>> {
        self.work.spend(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        let Value::Object(map) = schema else {
            return Some(None);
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
    ) -> Option<Option<&'a str>> {
        if let Some(Value::String(reference)) = map.get("$ref") {
            let (contents, resolver) = self.resolve(resolver, reference)?;
            if !std::ptr::eq(contents, schema) {
                if let Some(value) = self.pinned_value(&resolver, contents, depth + 1)? {
                    return Some(Some(value));
                }
            }
            if self.ignores_ref_siblings() {
                return Some(None);
            }
        }
        let constant = map.get("const").filter(|_| self.draft != Draft::Draft4);
        Some(match (constant, map.get("enum")) {
            (Some(Value::String(value)), _) => Some(value),
            (_, Some(Value::Array(values))) => match values.as_slice() {
                [Value::String(value)] => Some(value),
                _ => None,
            },
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use serde_json::{json, Map, Value};
    use test_case::test_case;

    use crate::{error::ValidationErrorKind, Draft, Keyword, ValidationError, Validator};

    // Counts the branches evaluated: members are visited in key order, so `aaa`, and the probe under
    // it, comes before the `kind` that rejects a branch.
    struct Probe(Arc<AtomicUsize>);

    impl<'i> Keyword<'i> for Probe {
        fn validate(&self, _: &'i Value) -> Result<(), ValidationError<'i>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn is_valid(&self, _: &'i Value) -> bool {
            self.0.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    fn build(schema: &Value, draft: Draft) -> (Validator, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let validator = crate::options()
            .with_draft(draft)
            .with_keyword("a-probe", move |_: &Map<String, Value>, _, _| {
                Ok(Box::new(Probe(Arc::clone(&counter))) as Box<dyn for<'i> Keyword<'i>>)
            })
            .build(schema)
            .expect("schema builds");
        (validator, calls)
    }

    fn branch(value: &str) -> Value {
        json!({
            "required": ["kind"],
            "properties": {
                "aaa": {"a-probe": true},
                "kind": {"const": value},
                "size": {"type": "integer"}
            }
        })
    }

    fn union(keyword: &str) -> Value {
        let branches: Vec<Value> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|v| branch(v))
            .collect();
        json!({ keyword: branches })
    }

    #[test_case("oneOf")]
    #[test_case("anyOf")]
    fn is_valid_evaluates_only_the_matching_branch(keyword: &str) {
        let (validator, calls) = build(&union(keyword), Draft::Draft202012);
        assert!(validator.is_valid(&json!({"aaa": 0, "kind": "d", "size": 1})));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test_case("oneOf")]
    #[test_case("anyOf")]
    fn validate_evaluates_only_the_matching_branch(keyword: &str) {
        let (validator, calls) = build(&union(keyword), Draft::Draft202012);
        assert!(validator
            .validate(&json!({"aaa": 0, "kind": "d", "size": 1}))
            .is_ok());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test_case("oneOf", &json!({"kind": "c", "size": 1}), true; "oneOf matching branch")]
    #[test_case("oneOf", &json!({"kind": "c", "size": "x"}), false; "oneOf matching branch fails elsewhere")]
    #[test_case("oneOf", &json!({"kind": "z"}), false; "oneOf unknown value")]
    #[test_case("oneOf", &json!({"kind": 1}), false; "oneOf non-string value")]
    #[test_case("oneOf", &json!({"size": 1}), false; "oneOf missing discriminator")]
    #[test_case("oneOf", &json!(5), false; "oneOf non-object matches every branch")]
    #[test_case("anyOf", &json!({"kind": "c", "size": 1}), true; "anyOf matching branch")]
    #[test_case("anyOf", &json!({"kind": "c", "size": "x"}), false; "anyOf matching branch fails elsewhere")]
    #[test_case("anyOf", &json!({"kind": "z"}), false; "anyOf unknown value")]
    #[test_case("anyOf", &json!({"kind": 1}), false; "anyOf non-string value")]
    #[test_case("anyOf", &json!({"size": 1}), false; "anyOf missing discriminator")]
    #[test_case("anyOf", &json!(5), true; "anyOf non-object matches every branch")]
    fn verdicts(keyword: &str, instance: &Value, expected: bool) {
        let (validator, _) = build(&union(keyword), Draft::Draft202012);
        assert_eq!(validator.is_valid(instance), expected);
        assert_eq!(validator.validate(instance).is_ok(), expected);
    }

    // A failing instance still reports every branch's errors.
    #[test]
    fn one_of_failure_keeps_every_branch_error() {
        let (validator, calls) = build(&union("oneOf"), Draft::Draft202012);
        let instance = json!({"aaa": 0, "kind": "z"});
        let error = validator
            .validate(&instance)
            .expect_err("no branch accepts `z`");
        assert!(matches!(
            error.kind(),
            ValidationErrorKind::OneOfNotValid { context } if context.len() == 5
        ));
        // Collecting each branch's errors visits every branch's `aaa`.
        assert!(calls.load(Ordering::Relaxed) >= 5);
    }

    #[test_case(json!({"$defs": {"x": branch("a")}, "oneOf": [{"$ref": "#/$defs/x"}, branch("b"), branch("c")]}); "through a reference")]
    #[test_case(json!({"oneOf": [{"allOf": [branch("a")]}, branch("b"), branch("c")]}); "pinned inside allOf only")]
    #[allow(clippy::needless_pass_by_value)]
    fn is_valid_follows_references(schema: Value) {
        let (validator, _) = build(&schema, Draft::Draft202012);
        assert!(validator.is_valid(&json!({"kind": "a"})));
        assert!(!validator.is_valid(&json!({"kind": "z"})));
    }

    // Draft 7 ignores keywords next to `$ref`, so this branch does not pin `kind` and accepts any value.
    #[test]
    fn draft7_ignores_pins_beside_a_reference() {
        let schema = json!({
            "definitions": {"open": {}},
            "oneOf": [
                {"$ref": "#/definitions/open", "required": ["kind"], "properties": {"kind": {"const": "a"}}},
                branch("b"),
                branch("c"),
            ]
        });
        let (validator, _) = build(&schema, Draft::Draft7);
        assert!(validator.is_valid(&json!({"kind": "z"})));
    }

    // Two branches pinning the same value can both match.
    #[test]
    fn duplicate_values_are_not_dispatched() {
        let schema = json!({"oneOf": [branch("a"), branch("a"), branch("b")]});
        let (validator, _) = build(&schema, Draft::Draft202012);
        assert!(!validator.is_valid(&json!({"kind": "a"})));
    }

    // A branch that pins nothing can match any value.
    #[test]
    fn unpinned_branch_is_not_dispatched() {
        let schema = json!({"oneOf": [branch("a"), branch("b"), {"required": ["size"]}]});
        let (validator, _) = build(&schema, Draft::Draft202012);
        assert!(validator.is_valid(&json!({"kind": "z", "size": 1})));
    }

    fn pinned_by(kind: &Value) -> Value {
        json!({"required": ["kind"], "properties": {"aaa": {"a-probe": true}, "kind": kind}})
    }

    // Pins behind a `$ref`, or next to one where the draft applies both.
    #[test_case(json!({"$ref": "#/$defs/a"}); "through a reference")]
    #[test_case(json!({"$ref": "#/$defs/open", "const": "a"}); "beside an open reference")]
    #[allow(clippy::needless_pass_by_value)]
    fn value_behind_a_reference_pins(kind: Value) {
        let schema = json!({
            "$defs": {"a": {"const": "a"}, "open": {}},
            "oneOf": [pinned_by(&kind), branch("b"), branch("c")]
        });
        let (validator, calls) = build(&schema, Draft::Draft202012);
        assert!(validator.is_valid(&json!({"aaa": 0, "kind": "a"})));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    // `flavor` sorts first but only one branch pins it; `kind` is pinned by all of them.
    #[test]
    fn a_key_every_branch_pins_is_chosen() {
        let first = json!({
            "required": ["flavor", "kind"],
            "properties": {"aaa": {"a-probe": true}, "flavor": {"const": "x"}, "kind": {"const": "a"}}
        });
        let schema = json!({"oneOf": [first, branch("b"), branch("c")]});
        let (validator, calls) = build(&schema, Draft::Draft202012);
        assert!(validator.is_valid(&json!({"aaa": 0, "kind": "c"})));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    // `true` accepts everything, `z` included.
    #[test]
    fn boolean_branch_is_not_dispatched() {
        let schema = json!({"oneOf": [true, branch("b"), branch("c")]});
        let (validator, _) = build(&schema, Draft::Draft202012);
        assert!(validator.is_valid(&json!({"kind": "z"})));
    }

    // None of these branches pins `kind`, so each accepts `z`.
    #[test_case(json!(true), Draft::Draft202012; "boolean subschema")]
    #[test_case(json!({"enum": ["a", "z"]}), Draft::Draft202012; "enum of several values")]
    #[test_case(json!({"$ref": "#/definitions/open", "const": "a"}), Draft::Draft7; "const beside a reference in draft 7")]
    #[test_case(json!({"$ref": "#/definitions/cycle"}), Draft::Draft202012; "reference cycle")]
    #[allow(clippy::needless_pass_by_value)]
    fn unpinned_value_is_not_dispatched(kind: Value, draft: Draft) {
        let schema = json!({
            "definitions": {"open": {}, "cycle": {"$ref": "#/definitions/cycle"}},
            "oneOf": [pinned_by(&kind), branch("b"), branch("c")]
        });
        let (validator, _) = build(&schema, draft);
        assert!(validator.is_valid(&json!({"kind": "z"})));
    }

    // A branch that is a reference cycle pins nothing and accepts everything.
    #[test]
    fn reference_cycle_branch_is_not_dispatched() {
        let schema = json!({
            "definitions": {"cycle": {"$ref": "#/definitions/cycle"}},
            "oneOf": [{"$ref": "#/definitions/cycle"}, branch("b"), branch("c")]
        });
        let (validator, _) = build(&schema, Draft::Draft202012);
        assert!(!validator.is_valid(&json!({"kind": "b"})));
        assert!(validator.is_valid(&json!({"kind": "z"})));
    }

    // Draft 4 has no `const`; a one-item `enum` pins instead.
    #[test_case("oneOf")]
    #[test_case("anyOf")]
    fn draft4_enum_pins(keyword: &str) {
        let branches: Vec<Value> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|value| {
                json!({
                    "required": ["kind"],
                    "properties": {"aaa": {"a-probe": true}, "kind": {"enum": [value]}}
                })
            })
            .collect();
        let (validator, calls) = build(&json!({ keyword: branches }), Draft::Draft4);
        assert!(validator.is_valid(&json!({"aaa": 0, "kind": "d"})));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!validator.is_valid(&json!({"aaa": 0, "kind": "z"})));
    }

    // Draft 4 has no `const`, so these branches pin nothing and each accepts any `kind`.
    #[test_case("oneOf", false; "oneOf")]
    #[test_case("anyOf", true; "anyOf")]
    fn draft4_const_does_not_pin(keyword: &str, expected: bool) {
        let (validator, _) = build(&union(keyword), Draft::Draft4);
        assert_eq!(validator.is_valid(&json!({"kind": "z"})), expected);
    }

    #[test_case("anyOf")]
    #[test_case("oneOf")]
    fn follows_refs_inside_embedded_resources(keyword: &str) {
        let nested = json!({
            "$id": "https://example.test/branch",
            "$defs": {"tag": {"const": "a"}},
            "required": ["kind"],
            "properties": {
                "aaa": {"a-probe": true},
                "kind": {"$ref": "#/$defs/tag"}
            }
        });

        let property_scope = pinned_by(&json!({
            "$id": "https://example.test/property",
            "$defs": {"tag": {"const": "a"}},
            "$ref": "#/$defs/tag"
        }));

        for first in [nested.clone(), json!({"allOf": [nested]}), property_scope] {
            let schema = json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$id": "https://example.test/root",
                "$defs": {"tag": {"const": "wrong"}},
                keyword: [first, branch("b"), branch("c")]
            });
            let (validator, calls) = build(&schema, Draft::Draft202012);
            let matching = json!({"aaa": 0, "kind": "a"});
            assert!(validator.is_valid(&matching));
            assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
            assert!(validator.validate(&matching).is_ok());
            assert!(validator.iter_errors(&matching).next().is_none());
            assert!(validator.evaluate(&matching).is_valid());
            assert!(!validator.is_valid(&json!({"kind": "wrong"})));

            calls.store(0, Ordering::Relaxed);
            assert!(validator.is_valid(&json!({"aaa": 0, "kind": "c"})));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
        }
    }

    #[test_case("anyOf")]
    #[test_case("oneOf")]
    fn does_not_infer_const_for_draft4_resources(keyword: &str) {
        let legacy = json!({
            "$id": "https://example.test/legacy",
            "id": "https://example.test/legacy",
            "$schema": "http://json-schema.org/draft-04/schema#",
            "required": ["kind"],
            "properties": {"kind": {"const": "a"}}
        });
        let property_scope = pinned_by(&json!({
            "$id": "https://example.test/property",
            "id": "https://example.test/property",
            "$schema": "http://json-schema.org/draft-04/schema#",
            "const": "a"
        }));
        for first in [legacy.clone(), json!({"allOf": [legacy]}), property_scope] {
            let schema = json!({keyword: [first, branch("b"), branch("c")]});
            let (validator, _) = build(&schema, Draft::Draft202012);
            let unpinned = json!({"kind": "z"});
            assert!(validator.is_valid(&unpinned));
            assert!(validator.validate(&unpinned).is_ok());
            assert!(validator.evaluate(&unpinned).is_valid());
            // Draft 4 also accepts b: it is ambiguous only for oneOf.
            let common = json!({"kind": "b"});
            assert_eq!(validator.is_valid(&common), keyword == "anyOf");
            assert_eq!(validator.evaluate(&common).is_valid(), keyword == "anyOf");
        }
    }

    #[test_case("anyOf")]
    #[test_case("oneOf")]
    fn does_not_infer_pins_from_vocabulary_disabled_by_custom_meta_schema(keyword: &str) {
        let meta = json!({
            "$id": "https://example.test/core-meta",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$vocabulary": {"https://json-schema.org/draft/2020-12/vocab/core": true}
        });
        let target = json!({
            "$id": "https://example.test/core-only",
            "$schema": "https://example.test/core-meta",
            "required": ["kind"],
            "properties": {"kind": {"const": "a"}}
        });
        let registry = crate::Registry::new()
            .add("https://example.test/core-meta", &meta)
            .expect("valid meta resource")
            .add("https://example.test/core-only", &target)
            .expect("valid resource")
            .prepare()
            .expect("valid registry");
        let schema = json!({
            keyword: [{"$ref": "https://example.test/core-only"}, branch("b"), branch("c")]
        });
        let validator = crate::draft202012::options()
            .with_registry(&registry)
            .build(&schema)
            .expect("schema builds");
        let instance = json!({"kind": "z"});
        assert!(validator.is_valid(&instance));
        assert!(validator.validate(&instance).is_ok());
        assert!(validator.evaluate(&instance).is_valid());
    }

    #[test]
    fn collects_shared_conjunction_once_and_obeys_work_budget() {
        let schema = json!({
            "$defs": {
                "requirements": {"required": ["kind"]},
                "tag": {"properties": {"kind": {"const": "a"}}},
                "shared": {"allOf": [{"$ref": "#/$defs/requirements"}, {"$ref": "#/$defs/tag"}]}
            },
            "allOf": [{"$ref": "#/$defs/shared"}, {"$ref": "#/$defs/shared"}]
        });
        let base = referencing::uri::from_str("https://example.test/root").expect("valid URI");
        let registry = crate::Registry::new()
            .add(base.as_str(), &schema)
            .expect("valid resource")
            .prepare()
            .expect("valid registry");
        let resolver = registry.resolver(base);
        let resolved = resolver.lookup("#").expect("locally registered schema");
        let mut work = super::Work::new();
        let mut pins = super::Pins::new(Draft::Draft202012, &mut work);
        pins.collect(&resolver, resolved.contents(), 0)
            .expect("small discovery");
        assert_eq!(pins.properties.len(), 1);
        assert_eq!(
            pins.required_values(None).expect("small pin search")["kind"],
            "a"
        );

        let mut work = super::Work(3);
        let mut pins = super::Pins::new(Draft::Draft202012, &mut work);
        assert!(pins.collect(&resolver, resolved.contents(), 0).is_none());
    }

    #[test]
    fn any_of_evaluate_dispatches_a_single_candidate_and_keeps_complete_failures() {
        let (validator, calls) = build(&union("anyOf"), Draft::Draft202012);
        let passing = json!({"aaa": 0, "kind": "d", "size": 1});
        let evaluation = validator.evaluate(&passing);
        assert!(evaluation.is_valid());
        assert_eq!(calls.swap(0, Ordering::Relaxed), 1);

        let failing = json!({"aaa": 0, "kind": "d", "size": "x"});
        let evaluation = validator.evaluate(&failing);
        assert!(!evaluation.is_valid());
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        let errors: Vec<_> = evaluation
            .iter_errors()
            .map(|error| (error.schema_location, error.instance_location.as_str()))
            .collect();
        assert_eq!(
            errors,
            [
                ("/anyOf/0/properties/kind/const", "/kind"),
                ("/anyOf/0/properties/size/type", "/size"),
                ("/anyOf/1/properties/kind/const", "/kind"),
                ("/anyOf/1/properties/size/type", "/size"),
                ("/anyOf/2/properties/kind/const", "/kind"),
                ("/anyOf/2/properties/size/type", "/size"),
                ("/anyOf/3/properties/size/type", "/size"),
                ("/anyOf/4/properties/kind/const", "/kind"),
                ("/anyOf/4/properties/size/type", "/size")
            ]
        );
    }
}

//! Configuration and entry points for canonicalization.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

use ahash::{AHashMap, AHashSet};
use referencing::{Draft, Registry, Retrieve, Uri};
use serde_json::Value;

use crate::{
    canonical::{
        context::{CanonicalizationContext, SharedRegexes},
        emptiness,
        ir::{RawJson, RawReason, Schema, SchemaKind},
        parse::{self, Seed},
        refold,
        schema::CanonicalSchema,
        CanonicalizationError, DefinitionMap, ROOT_DEFINITION_KEY,
    },
    compiler::{
        formats_are_assertions_by_default, normalize_base_uri, resolve_base_uri, validate_schema,
    },
    options::{PatternEngineOptions, PatternOptions},
};

/// Build a [`CanonicalizeOptions`] for configurable canonicalization.
#[must_use]
pub fn options() -> CanonicalizeOptions<'static> {
    CanonicalizeOptions::default()
}

/// Why a subschema admits no value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsatisfiableReason {
    /// Written as `false`.
    Literal,
    /// One part every value must satisfy admits nothing by itself. A subschema part has a
    /// reason of its own under its pointer.
    Empty(Cause),
    /// Each part admits values; no value satisfies all of them together.
    Conflict(Vec<Cause>),
}

/// A part of a schema object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// JSON Pointer of the schema object holding `keywords`, or of the subschema itself.
    pub pointer: String,
    /// Keywords of one family present at `pointer`; empty for a whole subschema.
    pub keywords: Vec<String>,
}

/// Configurable canonicalization entry point. Construct via [`options`].
#[derive(Default)]
pub struct CanonicalizeOptions<'r> {
    registry: Option<&'r Registry<'r>>,
    retriever: Option<Arc<dyn Retrieve>>,
    base_uri: Option<String>,
    pattern_options: PatternEngineOptions,
    draft: Option<Draft>,
    validate_formats: Option<bool>,
}

impl<'r> CanonicalizeOptions<'r> {
    /// Use a pre-built [`Registry`] for dialect and `$ref` resolution.
    #[must_use]
    pub fn with_registry(mut self, registry: &'r Registry<'r>) -> Self {
        self.registry = Some(registry);
        self
    }

    /// Fetch external resources that are not present in the registry.
    #[must_use]
    pub fn with_retriever(mut self, retriever: impl Retrieve + 'static) -> Self {
        self.retriever = Some(Arc::new(retriever));
        self
    }

    /// Refuse to fetch any reference that is not already in the registry.
    #[must_use]
    pub fn offline(mut self) -> Self {
        self.retriever = Some(Arc::new(crate::retriever::OfflineRetriever));
        self
    }

    /// Use this URI as the base for resolving relative references in the root schema.
    ///
    /// Takes precedence over the root `$id`.
    #[must_use]
    pub fn with_base_uri(mut self, base_uri: impl Into<String>) -> Self {
        self.base_uri = Some(base_uri.into());
        self
    }

    /// Use this draft for canonicalization, overriding `$schema` detection.
    #[must_use]
    pub fn with_draft(mut self, draft: Draft) -> Self {
        self.draft = Some(draft);
        self
    }

    /// Set whether canonicalization treats `format` as a validation assertion.
    ///
    /// Left unset, it follows the draft default (Draft 4/6/7 assert known formats; 2019-09/2020-12 annotate).
    /// Asserting lets incompatible format intersections like `date`/`uuid` collapse to `false`.
    #[must_use]
    pub fn should_validate_formats(mut self, enabled: bool) -> Self {
        self.validate_formats = Some(enabled);
        self
    }

    /// Select the regular-expression engine used for `pattern` compilation and membership.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn with_pattern_options<E>(mut self, options: PatternOptions<E>) -> Self {
        self.pattern_options = options.inner;
        self
    }

    /// Run canonicalization with the configured options.
    ///
    /// # Errors
    ///
    /// Same as [`crate::canonicalize`].
    pub fn canonicalize(self, value: &Value) -> Result<CanonicalSchema, CanonicalizationError> {
        self.prepare(value)?.reduce(value, None, false)
    }

    /// Prepare `value` for canonicalizing its subschemas.
    ///
    /// The document decides the draft, the base URI and what `#` means, so a subschema selected
    /// from a prepared document resolves its references as it does in place. Resolving the draft,
    /// validating the document and indexing it depends only on the document, so preparing once
    /// pays for it once however many subschemas are then selected.
    ///
    /// # Examples
    ///
    /// ```
    /// use jsonschema::canonical::options;
    /// use serde_json::json;
    ///
    /// let document = json!({
    ///     "$defs": {
    ///         "Named": {"type": "object", "required": ["name"]},
    ///         "Pet": {"allOf": [
    ///             {"$ref": "#/$defs/Named"},
    ///             {"properties": {"age": {"type": "integer", "minimum": 0}}}
    ///         ]}
    ///     }
    /// });
    ///
    /// let prepared = options().prepare(&document)?;
    /// assert_eq!(
    ///     prepared.canonicalize_at("/$defs/Pet")?.to_json_schema(),
    ///     json!({
    ///         "$schema": "https://json-schema.org/draft/2020-12/schema",
    ///         "type": "object",
    ///         "properties": {"age": {"type": "integer", "minimum": 0}},
    ///         "required": ["name"]
    ///     })
    /// );
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Same as [`canonicalize`](Self::canonicalize), for the document itself.
    pub fn prepare<'a>(
        self,
        value: &'a Value,
    ) -> Result<PreparedDocument<'a>, CanonicalizationError>
    where
        'r: 'a,
    {
        prepare(value, &self)
    }
}

/// A document indexed once, ready to canonicalize any number of its subschemas.
///
/// Built by [`CanonicalizeOptions::prepare`].
pub struct PreparedDocument<'a> {
    document: &'a Value,
    draft: Draft,
    pattern_options: PatternEngineOptions,
    validate_formats: bool,
    format_override: Option<bool>,
    // `None` when the draft is unknown: nothing resolves.
    resolution: Option<(Registry<'a>, Uri<String>)>,
    regexes: SharedRegexes,
    seed: Seed,
    locations: OnceLock<DocumentLocations<'a>>,
}

impl<'a> PreparedDocument<'a> {
    /// The draft the document was read under.
    #[must_use]
    pub fn draft(&self) -> Draft {
        self.draft
    }

    /// Canonicalize the document itself.
    ///
    /// # Errors
    ///
    /// Same as [`crate::canonicalize`].
    pub fn canonicalize(&self) -> Result<CanonicalSchema, CanonicalizationError> {
        self.reduce(self.document, None, true)
    }

    /// Canonicalize the subschema at `pointer`, in the document's context.
    ///
    /// # Errors
    ///
    /// Same as [`crate::canonicalize`], plus [`CanonicalizationError::PointerNotFound`] when
    /// `pointer` names nothing, and [`CanonicalizationError::UnsupportedResult`] if an opaque
    /// selection cannot be detached safely from the document's reference context.
    pub fn canonicalize_at(&self, pointer: &str) -> Result<CanonicalSchema, CanonicalizationError> {
        let target = referencing::pointer(self.document, pointer)
            .ok_or_else(|| CanonicalizationError::PointerNotFound(pointer.to_string()))?;
        match target {
            Value::Bool(_) | Value::Object(_) => self.reduce(
                target,
                (!std::ptr::eq(target, self.document)).then_some(pointer),
                true,
            ),
            other @ (Value::Null | Value::Number(_) | Value::String(_) | Value::Array(_)) => {
                Err(CanonicalizationError::InvalidSchemaType(other.to_string()))
            }
        }
    }

    /// The subschemas that admit no value, by pointer, each with why.
    ///
    /// A pointer visited in multiple dynamic contexts is omitted rather than assigning one
    /// context's result to every visit. A pointer left out is not proven satisfiable: an
    /// unmodeled document reports nothing, like
    /// [`Satisfiability::Unknown`](crate::canonical::Satisfiability).
    ///
    /// # Errors
    ///
    /// Same as [`crate::canonicalize`], for the document itself.
    pub fn unsatisfiable(
        &self,
    ) -> Result<BTreeMap<String, UnsatisfiableReason>, CanonicalizationError> {
        let Some((registry, base_uri)) = &self.resolution else {
            return Ok(BTreeMap::new());
        };
        let resolver = registry.resolver(base_uri.clone());
        let context =
            CanonicalizationContext::new(self.draft, self.pattern_options, self.validate_formats)
                .sharing_regexes(Arc::clone(&self.regexes));
        let Some(mut parsed) = parse::parse_tracking_nodes(self.document, &context, &resolver)?
        else {
            return Ok(BTreeMap::new());
        };
        // A node holding a reference may still fold to nothing once every body is known, as
        // `canonicalize` folds it; it is settled and named the same way here.
        let mut settled_reasons = AHashMap::default();
        if !parsed.unsettled.is_empty() {
            if let Some(settled) = refold::Settled::of(&parsed, &context) {
                for (key, body) in settled.definitions() {
                    if matches!(body.kind(), SchemaKind::False) {
                        parsed
                            .parsed_definitions
                            .insert(Arc::clone(key), parse::ParsedBody::Unsatisfiable);
                    }
                }
                let unsettled: AHashMap<usize, &Schema> = parsed
                    .unsettled
                    .iter()
                    .map(|(address, schema)| (*address, schema))
                    .collect();
                settle_nodes(
                    self.document,
                    &unsettled,
                    &settled,
                    &parsed.kept(),
                    &mut settled_reasons,
                );
            }
        }
        let mut named = AHashSet::default();
        let reasons = parsed
            .parsed_nodes
            .values()
            .filter_map(|node| match node {
                parse::ParsedNode::Unsatisfiable(reason) => Some(reason),
                parse::ParsedNode::Reference(_) => None,
            })
            .chain(settled_reasons.values());
        for reason in reasons {
            reason.for_each_node(&mut |address| {
                named.insert(address);
            });
        }
        let mut empties = Vec::new();
        let mut located = AHashMap::default();
        let mut named_bodies = AHashMap::new();
        locate_unsatisfiable(
            self.document,
            &mut String::new(),
            &parsed,
            &settled_reasons,
            &named,
            &mut empties,
            &mut located,
            &mut named_bodies,
        );
        Ok(empties
            .into_iter()
            .map(|(pointer, value, reason)| {
                let reason = resolve_reason(reason, &pointer, value, &located);
                (pointer, reason)
            })
            .collect())
    }

    fn reduce(
        &self,
        target: &Value,
        pointer: Option<&str>,
        use_seed: bool,
    ) -> Result<CanonicalSchema, CanonicalizationError> {
        let mut draft = self.draft;
        let location = pointer.filter(|_| self.resolution.is_some())
            .map(|pointer| self.locations().selection(self.document, pointer, target));
        if let Some((scope, known)) = location {
            draft = if known { scope.draft } else { scope.draft.detect(target) };            if draft == Draft::Unknown {
                return Err(CanonicalizationError::UnsupportedResult);
            }
            if !known || draft != self.draft {
                validate_schema(draft, target)?;
            }
        }
        let validate_formats = if draft == self.draft {
            self.validate_formats
        } else {
            self.format_override
                .unwrap_or_else(|| formats_are_assertions_by_default(draft))
        };
        let opaque = |target: &Value, reason: RawReason, reason_pointer: Option<Arc<str>>| {
            if pointer.is_some() && has_reference_keyword(target) {
                return Err(CanonicalizationError::UnsupportedResult);
            }
            Ok(CanonicalSchema::new(
                Schema::new(SchemaKind::Raw(RawJson::new(
                    target.clone(),
                    reason,
                    reason_pointer,
                ))),
                draft,
                self.pattern_options,
                validate_formats,
                Arc::new(DefinitionMap::new()),
                Arc::new(BTreeSet::new()),
            ))
        };
        let Some((registry, base_uri)) = &self.resolution else {
            return opaque(target, RawReason::UnknownDialect, None);
        };
        let mut resolver = registry.resolver(base_uri.clone());
        if let Some((scope, _)) = location {
            let mut resource = scope.resource;
            let mut ancestors = Vec::new();
            while let Some(index) = resource {
                let entry = &self.locations().resources[index];
                ancestors.push(entry.schema);
                resource = entry.parent;
            }
            for schema in ancestors.into_iter().rev() {
                resolver = resolver.in_subresource(schema)?;
            }
        }
        let context = CanonicalizationContext::new(draft, self.pattern_options, validate_formats)
            .sharing_regexes(Arc::clone(&self.regexes));
        let seed = use_seed.then_some(&self.seed);
        let Some(parsed) = parse::parse(target, &context, &resolver, seed)? else {
            let reason = raw_reason(&context);
            // Only an unmodeled construct sits at one node; a run out of allowance gave up on the
            // document as a whole.
            let pointer = (reason == RawReason::Unmodeled)
                .then(|| context.declined_at())
                .flatten()
                .and_then(|address| pointer_to(target, &mut String::new(), address));
            return opaque(target, reason, pointer);
        };
        let parsed = emptiness::fold_definitions(parsed, target, &context, &resolver)?;
        // Folded now every body is known, so this entry point and the set operations agree.
        let parsed = refold::through_targets(parsed, &context);
        let local = if parsed.definitions.is_empty() {
            BTreeSet::new()
        } else {
            let held = &self.locations().held;
            parsed
                .definitions
                .keys()
                .filter(|key| {
                    parsed
                        .sources
                        .get(*key)
                        .is_some_and(|source| held.contains(source))
                })
                .cloned()
                .collect()
        };
        let (inner, definitions, local) =
            (parsed.root, Arc::new(parsed.definitions), Arc::new(local));
        Ok(CanonicalSchema::new(
            inner,
            draft,
            self.pattern_options,
            validate_formats,
            definitions,
            local,
        ))
    }
    fn locations(&self) -> &DocumentLocations<'a> {
        self.locations
            .get_or_init(|| DocumentLocations::new(self.document, self.draft))
    }
}

fn node_address(value: &Value) -> usize {
    std::ptr::from_ref(value) as usize
}

#[derive(Clone, Copy)]
struct SchemaScope {
    draft: Draft,
    resource: Option<usize>,
}

struct ScopedResource<'a> {
    schema: referencing::ResourceRef<'a>,
    parent: Option<usize>,
}

struct DocumentLocations<'a> {
    held: AHashSet<usize>,
    scopes: AHashMap<usize, SchemaScope>,
    resources: Vec<ScopedResource<'a>>,
}

impl<'a> DocumentLocations<'a> {
    fn new(document: &'a Value, draft: Draft) -> Self {
        let mut held = AHashSet::new();
        let mut pending = vec![document];
        while let Some(value) = pending.pop() {
            held.insert(node_address(value));
            match value {
                Value::Object(map) => pending.extend(map.values()),
                Value::Array(items) => pending.extend(items),
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
            }
        }
        let mut scopes = AHashMap::new();
        let mut resources = Vec::new();
        let mut pending = vec![(document, SchemaScope { draft, resource: None })];
        while let Some((value, mut scope)) = pending.pop() {
            if scopes.contains_key(&node_address(value)) {
                continue;
            }
            let schema = scope.draft.create_resource_ref(value);
            // A pointer walk using the root's draft alone can miss IDs in an embedded dialect.
            // The base URI already accounts for the root ID (or its explicit override).
            if !std::ptr::eq(value, document) && schema.id().is_some() {
                let parent = scope.resource.replace(resources.len());
                resources.push(ScopedResource { schema, parent });
            }
            scopes.insert(node_address(value), scope);
            pending.extend(scope.draft.subresources_of(value).map(|child| (child, SchemaScope {
                draft: scope.draft.detect(child),
                resource: scope.resource,
            })));
        }
        Self { held, scopes, resources }
    }

    fn selection(&self, document: &Value, pointer: &str, target: &Value) -> (SchemaScope, bool) {
        if let Some(&scope) = self.scopes.get(&node_address(target)) {
            return (scope, true);
        }
        // Annotation values inherit the nearest schema's scope without being meta-validated.
        let mut pointer = pointer;
        while let Some((parent, _)) = pointer.rsplit_once('/') {
            if let Some(scope) = referencing::pointer(document, parent)
                .and_then(|value| self.scopes.get(&node_address(value)))
            {
                return (*scope, false);
            }
            pointer = parent;
        }
        (self.scopes[&node_address(document)], false)
    }
}

fn has_reference_keyword(target: &Value) -> bool {
    let mut pending = vec![target];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(map) => {
                if ["$ref", "$dynamicRef", "$recursiveRef"]
                    .iter()
                    .any(|key| map.contains_key(*key))
                {
                    return true;
                }
                pending.extend(map.values());
            }
            Value::Array(items) => pending.extend(items),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }
    false
}

/// Validate the document and index it for reference resolution.
fn prepare<'a, 'r: 'a>(
    value: &'a Value,
    options: &CanonicalizeOptions<'r>,
) -> Result<PreparedDocument<'a>, CanonicalizationError> {
    // Only a boolean or object is a schema document.
    match value {
        Value::Bool(_) | Value::Object(_) => {}
        other @ (Value::Null | Value::Number(_) | Value::String(_) | Value::Array(_)) => {
            return Err(CanonicalizationError::InvalidSchemaType(other.to_string()))
        }
    }
    let pattern_options = options.pattern_options;
    let draft = detect_draft(value, options.draft, options.registry)?;
    if draft == Draft::Unknown {
        return Ok(PreparedDocument {
            document: value,
            draft,
            pattern_options,
            validate_formats: options.validate_formats.unwrap_or(false),
            format_override: options.validate_formats,
            resolution: None,
            regexes: SharedRegexes::default(),
            seed: Seed::default(),
            locations: OnceLock::new(),
        });
    }
    let validate_formats = options
        .validate_formats
        .unwrap_or_else(|| formats_are_assertions_by_default(draft));
    validate_schema(draft, value)?;
    let resource = draft.create_resource_ref(value);
    let base_uri = resolve_base_uri(options.base_uri.as_ref(), resource.id())?;
    let mut builder = match options.registry {
        Some(registry) => registry.add(base_uri.as_str(), resource)?,
        None => Registry::new().add(base_uri.as_str(), resource)?,
    };
    if let Some(retriever) = &options.retriever {
        builder = builder.retriever(Arc::clone(retriever));
    }
    let registry = builder.draft(draft).prepare()?;
    let base_uri = normalize_base_uri(&registry, &base_uri);
    Ok(PreparedDocument {
        document: value,
        draft,
        pattern_options,
        validate_formats,
        format_override: options.validate_formats,
        resolution: Some((registry, base_uri)),
        regexes: SharedRegexes::default(),
        seed: Seed::default(),
        locations: OnceLock::new(),
    })
}

/// Resolve the draft: an explicit override, else detected from `$schema`.
fn detect_draft<'r>(
    value: &Value,
    draft: Option<Draft>,
    registry: Option<&'r Registry<'r>>,
) -> Result<Draft, CanonicalizationError> {
    let mut options = crate::options();
    if let Some(draft) = draft {
        options = options.with_draft(draft);
    }
    if let Some(registry) = registry {
        options = options.with_registry(registry);
    }
    options
        .draft_for(value)
        .map_err(CanonicalizationError::from)
}

/// Whether the body `key` names is unsatisfiable, reading through a chain of pointers as
/// [`CanonicalSchema::satisfiability`] does.
fn names_unsatisfiable_body<'p>(
    parsed: &'p parse::ParseOutput,
    key: &'p str,
    known: &mut AHashMap<&'p str, bool>,
) -> bool {
    let mut key = key;
    let mut walked = AHashSet::new();
    let empty = loop {
        if let Some(empty) = known.get(key) {
            break *empty;
        }
        if !walked.insert(key) {
            break false;
        }
        match parsed.parsed_definitions.get(key) {
            Some(parse::ParsedBody::Unsatisfiable) => break true,
            Some(parse::ParsedBody::Reference(next)) => {
                key = next.as_ref();
                continue;
            }
            None => {}
        }
        let body = if key == ROOT_DEFINITION_KEY {
            &parsed.root
        } else {
            match parsed.definitions.get(key) {
                Some(body) => body,
                None => break false,
            }
        };
        match body.kind() {
            SchemaKind::False => break true,
            SchemaKind::Reference(next) => key = next.as_ref(),
            SchemaKind::MultiType(_)
            | SchemaKind::TypedGroup { .. }
            | SchemaKind::String(_)
            | SchemaKind::Integer(_)
            | SchemaKind::Number(_)
            | SchemaKind::Array(_)
            | SchemaKind::Object(_)
            | SchemaKind::Const(_)
            | SchemaKind::Enum(_)
            | SchemaKind::Not(_)
            | SchemaKind::AllOf(_)
            | SchemaKind::AnyOf(_)
            | SchemaKind::OneOf(_)
            | SchemaKind::True
            | SchemaKind::Raw(_) => break false,
        }
    };
    known.extend(walked.into_iter().map(|key| (key, empty)));
    empty
}

/// Walk `value` alongside what the parse made of each node, naming the unsatisfiable ones by pointer.
/// What stopped the run, read off the context the parse left behind. An exhausted allowance also
/// records an approximation, so it is asked about first.
fn raw_reason(context: &CanonicalizationContext) -> RawReason {
    if context.outgrew_distribution() {
        RawReason::OutgrewIntersections
    } else if context.saw_inexact_intersection() {
        RawReason::InexactIntersection
    } else if context.outgrew_cases() {
        RawReason::OutgrewCases
    } else {
        RawReason::Unmodeled
    }
}

/// The pointer naming the node at `address`, or `None` where the parse declined on a schema it
/// rewrote, which the document no longer holds.
fn pointer_to(value: &Value, pointer: &mut String, address: usize) -> Option<Arc<str>> {
    if std::ptr::from_ref(value) as usize == address {
        return Some(Arc::from(pointer.as_str()));
    }
    let restore = pointer.len();
    let mut children = |children: Box<dyn Iterator<Item = (String, &Value)> + '_>| {
        for (segment, child) in children {
            pointer.push('/');
            pointer.push_str(&segment);
            if let Some(found) = pointer_to(child, pointer, address) {
                return Some(found);
            }
            pointer.truncate(restore);
        }
        None
    };
    match value {
        Value::Object(map) => children(Box::new(map.iter().map(|(key, child)| {
            let mut segment = String::new();
            referencing::write_escaped_str(&mut segment, key);
            (segment, child)
        }))),
        Value::Array(items) => children(Box::new(
            items
                .iter()
                .enumerate()
                .map(|(index, child)| (index.to_string(), child)),
        )),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => None,
    }
}

/// An empty node as the walk found it: the recorded reason, or a pointer whose body is empty.
#[derive(Clone, Copy)]
enum Emptiness<'p> {
    Recorded(&'p parse::RecordedReason),
    ReferenceBody,
}

/// Walk `value`, settling every node the parse left holding a reference and naming why the ones
/// that fold to nothing admit no value.
fn settle_nodes(
    value: &Value,
    unsettled: &AHashMap<usize, &Schema>,
    settled: &refold::Settled,
    kept: &parse::Kept<'_>,
    out: &mut AHashMap<usize, parse::RecordedReason>,
) {
    let address = std::ptr::from_ref(value) as usize;
    if let (Some(schema), Value::Object(map)) = (unsettled.get(&address), value) {
        let folds_to_nothing = settled
            .settle(schema)
            .is_some_and(|folded| matches!(folded.kind(), SchemaKind::False));
        if folds_to_nothing {
            let sides: Vec<(parse::PartKind, Schema)> = kept
                .parts
                .get(&address)
                .expect("an unsettled node kept its sides")
                .iter()
                .map(|(kind, side)| (*kind, settled.settle(side).unwrap_or_else(|| side.clone())))
                .collect();
            out.insert(
                address,
                parse::attribute(address, map, &sides, settled.context(), kept),
            );
        }
    }
    match value {
        Value::Object(map) => {
            for child in map.values() {
                settle_nodes(child, unsettled, settled, kept, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                settle_nodes(child, unsettled, settled, kept, out);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Walk `value` alongside what the parse made of each node, collecting the empty nodes and the
/// pointer of every node a recorded cause names.
fn locate_unsatisfiable<'v>(
    value: &'v Value,
    pointer: &mut String,
    parsed: &'v parse::ParseOutput,
    settled: &'v AHashMap<usize, parse::RecordedReason>,
    named: &AHashSet<usize>,
    empties: &mut Vec<(String, &'v Value, Emptiness<'v>)>,
    located: &mut AHashMap<usize, (String, &'v Value)>,
    named_bodies: &mut AHashMap<&'v str, bool>,
) {
    let address = std::ptr::from_ref(value) as usize;
    if named.contains(&address) {
        located.insert(address, (pointer.clone(), value));
    }
    if let Some(reason) = settled.get(&address) {
        empties.push((pointer.clone(), value, Emptiness::Recorded(reason)));
    } else {
        match parsed.parsed_nodes.get(&std::ptr::from_ref(value)) {
            Some(parse::ParsedNode::Unsatisfiable(reason)) => {
                empties.push((pointer.clone(), value, Emptiness::Recorded(reason)));
            }
            Some(parse::ParsedNode::Reference(key))
                if names_unsatisfiable_body(parsed, key, named_bodies) =>
            {
                empties.push((pointer.clone(), value, Emptiness::ReferenceBody));
            }
            Some(parse::ParsedNode::Reference(_)) | None => {}
        }
    }
    let restore = pointer.len();
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                pointer.push('/');
                referencing::write_escaped_str(pointer, key);
                locate_unsatisfiable(
                    child,
                    pointer,
                    parsed,
                    settled,
                    named,
                    empties,
                    located,
                    named_bodies,
                );
                pointer.truncate(restore);
            }
        }
        Value::Array(items) => {
            let mut index_buffer = itoa::Buffer::new();
            for (index, child) in items.iter().enumerate() {
                pointer.push('/');
                pointer.push_str(index_buffer.format(index));
                locate_unsatisfiable(
                    child,
                    pointer,
                    parsed,
                    settled,
                    named,
                    empties,
                    located,
                    named_bodies,
                );
                pointer.truncate(restore);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn resolve_reason(
    reason: Emptiness<'_>,
    pointer: &str,
    value: &Value,
    located: &AHashMap<usize, (String, &Value)>,
) -> UnsatisfiableReason {
    match reason {
        Emptiness::Recorded(parse::RecordedReason::Literal) => UnsatisfiableReason::Literal,
        Emptiness::Recorded(parse::RecordedReason::Empty(cause)) => {
            UnsatisfiableReason::Empty(resolve_cause(cause, pointer, value, located))
        }
        Emptiness::Recorded(parse::RecordedReason::Conflict(causes)) => {
            UnsatisfiableReason::Conflict(
                causes
                    .iter()
                    .map(|cause| resolve_cause(cause, pointer, value, located))
                    .collect(),
            )
        }
        Emptiness::ReferenceBody => UnsatisfiableReason::Empty(Cause {
            pointer: pointer.to_string(),
            keywords: family_keywords(parse::PartKind::Reference, value),
        }),
    }
}

/// A cause naming a node the document does not hold (a rewritten object's child) falls back to
/// what it was narrowed from, and past that to the keyword holding it at the empty node itself.
fn resolve_cause(
    cause: &parse::RecordedCause,
    enclosing: &str,
    enclosing_value: &Value,
    located: &AHashMap<usize, (String, &Value)>,
) -> Cause {
    match located.get(&cause.node) {
        Some((pointer, value)) => Cause {
            pointer: pointer.clone(),
            keywords: cause
                .kind
                .map_or_else(Vec::new, |kind| family_keywords(kind, value)),
        },
        None => match &cause.origin {
            Some(origin) => resolve_cause(origin, enclosing, enclosing_value, located),
            None => Cause {
                pointer: enclosing.to_string(),
                keywords: family_keywords(
                    cause.kind.unwrap_or(parse::PartKind::Branch),
                    enclosing_value,
                ),
            },
        },
    }
}

/// The family's keywords the object holds, in family order.
fn family_keywords(kind: parse::PartKind, value: &Value) -> Vec<String> {
    let map = value.as_object().expect("a cause names a schema object");
    kind.keywords()
        .iter()
        .filter(|keyword| map.contains_key(**keyword))
        .map(|keyword| (*keyword).to_string())
        .collect()
}

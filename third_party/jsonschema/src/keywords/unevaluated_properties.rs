//! Implementation of the `unevaluatedProperties` keyword.
//!
//! This keyword validates properties that were not evaluated by other keywords like
//! `properties`, `additionalProperties`, `patternProperties`, or nested schemas in
//! combinators (`allOf`, `anyOf`, `oneOf`), conditionals, and references.
//!
//! Coverage is compiled into an arena of shared nodes, including non-owning back edges.
use ahash::AHashSet;

use serde_json::{Map, Value};
use std::{
    borrow::Cow,
    fmt,
    sync::{Arc, OnceLock},
};

use crate::{
    compiler,
    evaluation::{Annotations, ChildList, ErrorDescription},
    node::SchemaNode,
    paths::{LazyLocation, Location, RefTracker},
    unfinished_matches::MatchSite,
    validator::{EvaluationResult, Validate, ValidationContext},
    Json, Node, Object, SerdeJson, ValidationError,
};

use super::{
    pattern_properties::invalid_regex,
    unevaluated_shared::{self as shared, Active, Builder, Graph, MarkerId},
    CompilationResult,
};

/// Evaluated properties for a schema whose set cannot depend on the instance.
#[derive(Default)]
struct StaticEvaluated {
    names: AHashSet<String>,
    patterns: Patterns,
    /// `additionalProperties` anywhere evaluates everything.
    saturated: bool,
    /// An `allOf` contributed. The true/false answer matches the walk, the errors may not.
    verdict_only: bool,
}

impl StaticEvaluated {
    #[inline]
    fn covers(
        &self,
        property: &str,
        ctx: &mut ValidationContext,
        site: impl Fn(&Location) -> MatchSite,
    ) -> bool {
        self.names.contains(property) || self.patterns.is_match(property, ctx, site)
    }
}

/// `patternProperties` regexes built with the configured engine, as `patternProperties` builds them.
/// One list per engine keeps the engine choice out of the per-pattern loop.
#[derive(Clone, Default)]
struct Patterns {
    fancy: Vec<Pattern<fancy_regex::Regex>>,
    standard: Vec<Pattern<regex::Regex>>,
}

#[derive(Clone)]
struct Pattern<R> {
    regex: Arc<R>,
    /// The `patternProperties` subschema for this pattern.
    location: Location,
    absolute_location: Option<Arc<referencing::Uri<String>>>,
}

impl Patterns {
    fn push<F: Json>(&mut self, ctx: &compiler::Context<'_, F>, pattern: &str) -> Result<(), ()> {
        let location = ctx.location().clone();
        let absolute_location = ctx.absolute_location(&location);
        match ctx.config().pattern_options() {
            crate::options::PatternEngineOptions::FancyRegex { .. } => {
                self.fancy.push(Pattern {
                    regex: ctx.get_or_compile_regex(pattern)?,
                    location,
                    absolute_location,
                });
            }
            crate::options::PatternEngineOptions::Regex { .. } => {
                self.standard.push(Pattern {
                    regex: ctx.get_or_compile_standard_regex(pattern)?,
                    location,
                    absolute_location,
                });
            }
        }
        Ok(())
    }

    fn extend(&mut self, other: &Patterns) {
        self.fancy.extend(other.fancy.iter().cloned());
        self.standard.extend(other.standard.iter().cloned());
    }

    fn is_empty(&self) -> bool {
        self.fancy.is_empty() && self.standard.is_empty()
    }

    #[inline]
    fn is_match(
        &self,
        property: &str,
        ctx: &mut ValidationContext,
        site: impl Fn(&Location) -> MatchSite,
    ) -> bool {
        self.fancy.iter().any(|pattern| {
            ctx.is_match(&*pattern.regex, property, || {
                site(&pattern.location).with_absolute_location(pattern.absolute_location.as_ref())
            })
        }) || self.standard.iter().any(|pattern| {
            ctx.is_match(&*pattern.regex, property, || {
                site(&pattern.location).with_absolute_location(pattern.absolute_location.as_ref())
            })
        })
    }
}

/// Holds compiled validators for property evaluation in unevaluatedProperties.
/// This structure is built during schema compilation and used during validation.
pub(crate) struct PropertyValidators<F: Json = SerdeJson> {
    /// Property names from "properties" keyword for O(1) lookup
    properties: AHashSet<String>,
    /// Validator from "additionalProperties" keyword
    additional: Option<SchemaNode<F>>,
    /// Patterns from "patternProperties" keyword
    pattern_properties: Patterns,
    /// Validator from "unevaluatedProperties" keyword itself
    unevaluated: Option<SchemaNode<F>>,
    /// Validators from "allOf" keyword - both the schema and its property validators
    all_of: Branches<F>,
    /// Validators from "anyOf" keyword
    any_of: Branches<F>,
    /// Validators from "oneOf" keyword
    one_of: Branches<F>,
    /// Conditional validators from "if/then/else" keywords
    conditional: Option<Box<ConditionalValidators<F>>>,
    /// Reference validators from "$ref" keyword
    /// Arena index, including for circular references
    ref_: Option<MarkerId>,
    /// Reference validators from "$dynamicRef" keyword
    /// Arena index, including for circular references
    dynamic_ref: Option<MarkerId>,
    /// Validators from "$recursiveRef" keyword (Draft 2019-09 only)
    /// Arena index, including for circular references
    recursive_ref: Option<MarkerId>,
    /// Schema-valued dependencies evaluate the same instance when their trigger is present.
    dependent: Vec<DependentEntry<F>>,
}

impl<F: Json> fmt::Debug for PropertyValidators<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertyValidators").finish_non_exhaustive()
    }
}

/// Conditional validators from "if/then/else" keywords
struct ConditionalValidators<F: Json = SerdeJson> {
    condition: SchemaNode<F>,
    /// `None` for a boolean `if`, which evaluates nothing.
    if_: Option<MarkerId>,
    then_: Option<MarkerId>,
    else_: Option<MarkerId>,
}

impl<F: Json> fmt::Debug for ConditionalValidators<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConditionalValidators")
            .finish_non_exhaustive()
    }
}

impl<F: Json> PropertyValidators<F> {
    /// Collects evaluated properties into `out`; `false` if any applicator makes the set
    /// instance-dependent. `root` skips the `unevaluatedProperties` being optimized.
    fn collect_static(
        graph: &Graph<Self>,
        id: MarkerId,
        root: bool,
        out: &mut StaticEvaluated,
        visited: &mut AHashSet<MarkerId>,
    ) -> bool {
        let node = &graph[id];
        if !node.any_of.is_empty()
            || !node.one_of.is_empty()
            || !node.dependent.is_empty()
            || node.conditional.is_some()
            || node.dynamic_ref.is_some()
            || node.recursive_ref.is_some()
            || (!root && node.unevaluated.is_some())
        {
            return false;
        }
        if !visited.insert(id) {
            return true;
        }

        out.names.extend(node.properties.iter().cloned());
        out.patterns.extend(&node.pattern_properties);
        out.saturated |= node.additional.is_some();

        for (_, branch) in &node.all_of {
            if let Some(branch) = branch {
                out.verdict_only = true;
                if !Self::collect_static(graph, *branch, false, out, visited) {
                    return false;
                }
            }
        }
        node.ref_.map_or(true, |target| {
            Self::collect_static(graph, target, false, out, visited)
        })
    }

    /// Mark coverage for one in-place schema application.
    fn mark<'i>(
        graph: &Graph<Self>,
        id: MarkerId,
        active: &mut Active,
        instance: &F::Node<'i>,
        properties: &mut AHashSet<Cow<'i, str>>,
        ctx: &mut ValidationContext,
        include_unevaluated: bool,
    ) {
        let node = &graph[id];
        let identity = instance.identity();
        if identity.is_some() {
            if ctx.enter_marking(std::ptr::from_ref(node) as usize, identity) {
                return;
            }
        } else {
            if active.contains(&id) {
                return;
            }
            active.push(id);
        }
        node.mark_inner(
            graph,
            active,
            instance,
            properties,
            ctx,
            include_unevaluated,
        );
        if identity.is_some() {
            ctx.exit_marking();
        } else {
            active.pop();
        }
    }

    fn mark_inner<'i>(
        &self,
        graph: &Graph<Self>,
        active: &mut Active,
        instance: &F::Node<'i>,
        properties: &mut AHashSet<Cow<'i, str>>,
        ctx: &mut ValidationContext,
        include_unevaluated: bool,
    ) {
        for target in [self.ref_, self.recursive_ref, self.dynamic_ref]
            .into_iter()
            .flatten()
        {
            Self::mark(graph, target, active, instance, properties, ctx, true);
        }

        // Process properties on the instance
        if let Some(obj) = instance.as_object() {
            // Mark properties from "properties" keyword (O(1) lookup)
            for (property, _) in obj.members() {
                if self.properties.contains(property.as_ref()) {
                    properties.insert(property.into());
                }
            }

            // Check "patternProperties" keyword - mark if property name matches
            if !self.pattern_properties.is_empty() {
                for (property, _) in obj.members() {
                    if properties.contains(property.as_ref()) {
                        continue; // Already marked by "properties"
                    }
                    if self
                        .pattern_properties
                        .is_match(property.as_ref(), ctx, MatchSite::schema)
                    {
                        properties.insert(property.into());
                    }
                }
            }

            // Check "additionalProperties" keyword - applies to properties NOT in properties/patternProperties
            // This must be done after marking all properties/patternProperties to avoid order dependency
            if self.additional.is_some() {
                for (property, _) in obj.members() {
                    // Only mark if not already marked by properties or patternProperties
                    if !properties.contains(property.as_ref()) {
                        properties.insert(property.into());
                    }
                }
            }

            for (dep_property, node, target) in &self.dependent {
                if obj.get(dep_property).is_some() && node.is_valid(instance, ctx) {
                    Self::mark(graph, *target, active, instance, properties, ctx, true);
                }
            }
        }

        // Handle "if/then/else" keywords
        if let Some(conditional) = &self.conditional {
            conditional.mark(graph, active, instance, properties, ctx);
        }

        // Handle "allOf" keyword
        for (node, validators) in &self.all_of {
            if let Some(id) = validators {
                if node.is_valid(instance, ctx) {
                    Self::mark(graph, *id, active, instance, properties, ctx, true);
                }
            }
        }

        // Handle "anyOf" keyword
        for (node, validators) in &self.any_of {
            if let Some(id) = validators {
                if node.is_valid(instance, ctx) {
                    Self::mark(graph, *id, active, instance, properties, ctx, true);
                }
            }
        }

        // Handle "oneOf" keyword - only if exactly one matches
        // Short-circuit: stop checking after finding 2 matches
        let mut match_count = 0;
        let mut matched_validators = None;
        for (node, validators) in &self.one_of {
            if node.is_valid(instance, ctx) {
                match_count += 1;
                if match_count > 1 {
                    break; // More than one match, don't mark any properties
                }
                matched_validators = *validators;
            }
        }
        if match_count == 1 {
            if let Some(validators) = matched_validators {
                Self::mark(graph, validators, active, instance, properties, ctx, true);
            }
        }

        // Root callers apply their own unevaluated schema exactly once after collecting coverage.
        // Nested markers propagate their own result to adjacent schemas.
        if include_unevaluated {
            if let (Some(object), Some(validator)) = (instance.as_object(), &self.unevaluated) {
                for (property, value) in object.members() {
                    if !properties.contains(property.as_ref()) && validator.is_valid(&value, ctx) {
                        properties.insert(property.into());
                    }
                }
            }
        }
    }
}

impl<F: Json> ConditionalValidators<F> {
    fn mark<'i>(
        &self,
        graph: &Graph<PropertyValidators<F>>,
        active: &mut Active,
        instance: &F::Node<'i>,
        properties: &mut AHashSet<Cow<'i, str>>,
        ctx: &mut ValidationContext,
    ) {
        if self.condition.is_valid(instance, ctx) {
            if let Some(if_) = self.if_ {
                PropertyValidators::mark(graph, if_, active, instance, properties, ctx, true);
            }
            if let Some(then_) = self.then_ {
                PropertyValidators::mark(graph, then_, active, instance, properties, ctx, true);
            }
        } else if let Some(else_) = self.else_ {
            PropertyValidators::mark(graph, else_, active, instance, properties, ctx, true);
        }
    }
}

fn compile_markers<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<MarkerId, ValidationError<'a>> {
    let id = match graph.reserve(ctx, parent) {
        Ok(new) => new,
        Err(existing) => return Ok(existing),
    };
    let siblings = ctx.supports_adjacent_validation() || !parent.contains_key("$ref");
    let node = PropertyValidators {
        ref_: compile_ref(ctx, parent, "$ref", graph)?,
        dynamic_ref: if siblings {
            compile_ref(ctx, parent, "$dynamicRef", graph)?
        } else {
            None
        },
        recursive_ref: if siblings {
            compile_ref(ctx, parent, "$recursiveRef", graph)?
        } else {
            None
        },
        conditional: if siblings {
            compile_conditional(ctx, parent, graph)?
        } else {
            None
        },
        all_of: if siblings {
            compile_branches(ctx, parent, "allOf", graph)?
        } else {
            Vec::new()
        },
        any_of: if siblings {
            compile_branches(ctx, parent, "anyOf", graph)?
        } else {
            Vec::new()
        },
        one_of: if siblings {
            compile_branches(ctx, parent, "oneOf", graph)?
        } else {
            Vec::new()
        },
        unevaluated: if siblings {
            compile_subschema(ctx, parent, "unevaluatedProperties")?
        } else {
            None
        },
        additional: if siblings {
            compile_subschema(ctx, parent, "additionalProperties")?
        } else {
            None
        },
        properties: if siblings && shared::builtin(ctx, "properties") {
            parent
                .get("properties")
                .and_then(Value::as_object)
                .map_or_else(AHashSet::new, |properties| {
                    properties.keys().cloned().collect()
                })
        } else {
            AHashSet::new()
        },
        pattern_properties: if siblings && shared::builtin(ctx, "patternProperties") {
            compile_pattern_properties(ctx, parent)?
        } else {
            Patterns::default()
        },
        dependent: if siblings {
            compile_dependent(ctx, parent, graph)?
        } else {
            Vec::new()
        },
    };
    graph.fill(id, node);
    Ok(id)
}

fn compile_subschema<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    keyword: &'static str,
) -> Result<Option<SchemaNode<F>>, ValidationError<'a>> {
    if !shared::builtin(ctx, keyword) {
        return Ok(None);
    }
    let Some(schema) = parent.get(keyword) else {
        return Ok(None);
    };
    let at = ctx.new_at_location(keyword);
    compiler::compile_coverage_node(&at, at.as_resource_ref(schema)).map(Some)
}

fn compile_ref<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &Map<String, Value>,
    keyword: &str,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<Option<MarkerId>, ValidationError<'a>> {
    let Some(resolved) = shared::lookup(ctx, parent, keyword)? else {
        return Ok(None);
    };
    let (contents, resolver, draft) = resolved.into_inner();
    let Value::Object(schema) = contents else {
        return Ok(None);
    };
    let vocabularies = resolver.find_vocabularies(draft, contents);
    let inner =
        ctx.with_resolver_and_draft(resolver, draft, vocabularies, ctx.location().clone())?;
    compile_markers(&inner, schema, graph)
        .map(Some)
        .map_err(ValidationError::to_owned)
}

fn compile_pattern_properties<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
) -> Result<Patterns, ValidationError<'a>> {
    let Some(Value::Object(patterns)) = parent.get("patternProperties") else {
        return Ok(Patterns::default());
    };

    let pat_ctx = ctx.new_at_location("patternProperties");
    let mut result = Patterns::default();

    for (pattern, schema) in patterns {
        let schema_ctx = pat_ctx.new_at_location(pattern.as_str());
        let Ok(()) = result.push(&schema_ctx, pattern) else {
            return Err(invalid_regex(&schema_ctx, pattern));
        };
        compiler::compile_coverage_node(&schema_ctx, schema_ctx.as_resource_ref(schema))
            .map_err(ValidationError::to_owned)?;
    }

    Ok(result)
}

/// Enter the branch resource so nested identifiers and dialects apply to its coverage.
fn compile_branch<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    schema: &'a Value,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<Option<MarkerId>, ValidationError<'a>> {
    let Value::Object(parent) = schema else {
        return Ok(None);
    };
    let inner = ctx.in_subresource(ctx.as_resource_ref(schema))?;
    compile_markers(&inner, parent, graph).map(Some)
}

fn compile_conditional<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<Option<Box<ConditionalValidators<F>>>, ValidationError<'a>> {
    if !shared::builtin(ctx, "if") {
        return Ok(None);
    }
    let Some(schema @ (Value::Object(_) | Value::Bool(_))) = parent.get("if") else {
        return Ok(None);
    };
    let if_ctx = ctx.new_at_location("if");
    let condition = compiler::compile_coverage_node(&if_ctx, if_ctx.as_resource_ref(schema))?;
    Ok(Some(Box::new(ConditionalValidators {
        condition,
        if_: compile_branch(&if_ctx, schema, graph)?,
        then_: parent
            .get("then")
            .map(|schema| compile_branch(&ctx.new_at_location("then"), schema, graph))
            .transpose()?
            .flatten(),
        else_: parent
            .get("else")
            .map(|schema| compile_branch(&ctx.new_at_location("else"), schema, graph))
            .transpose()?
            .flatten(),
    })))
}

type Branches<F> = Vec<(Box<dyn Validate<F>>, Option<MarkerId>)>;

fn compile_branches<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    keyword: &'static str,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<Branches<F>, ValidationError<'a>> {
    if !shared::builtin(ctx, keyword) {
        return Ok(Vec::new());
    }
    let Some(Value::Array(schemas)) = parent.get(keyword) else {
        return Ok(Vec::new());
    };
    let at = ctx.new_at_location(keyword);
    let mut result = Vec::with_capacity(schemas.len());
    for (idx, schema) in schemas.iter().enumerate() {
        // Only oneOf needs boolean branches to count matches. They make no coverage.
        if schema.is_object() || (keyword == "oneOf" && schema.is_boolean()) {
            let at = at.new_at_location(idx);
            let node = compiler::compile_coverage_branch(&at, at.as_resource_ref(schema))?;
            result.push((node, compile_branch(&at, schema, graph)?));
        }
    }
    Ok(result)
}

type DependentEntry<F> = (<F as Json>::PreparedKey, SchemaNode<F>, MarkerId);

fn compile_dependent<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    graph: &mut Builder<PropertyValidators<F>>,
) -> Result<Vec<DependentEntry<F>>, ValidationError<'a>> {
    let mut result = Vec::new();
    for keyword in ["dependentSchemas", "dependencies"] {
        if !shared::builtin(ctx, keyword) {
            continue;
        }
        if let Some(Value::Object(map)) = parent.get(keyword) {
            let at = ctx.new_at_location(keyword);
            for (property, schema) in map {
                let at = at.new_at_location(property.as_str());
                // A boolean or property-name dependency supplies no coverage.
                if let Some(id) = compile_branch(&at, schema, graph)? {
                    let node = compiler::compile_coverage_node(&at, at.as_resource_ref(schema))?;
                    result.push((F::prepare_key(property), node, id));
                }
            }
        }
    }
    Ok(result)
}

/// Validator for the `unevaluatedProperties` keyword.
pub(crate) struct UnevaluatedPropertiesValidator<F: Json = SerdeJson> {
    location: Location,
    graph: Graph<PropertyValidators<F>>,
    root: MarkerId,
    /// Filled on first use: `$ref` targets are wired up only after compilation.
    static_evaluated: OnceLock<Option<StaticEvaluated>>,
}

impl<F: Json> UnevaluatedPropertiesValidator<F> {
    /// Only for callers that need the true/false answer. A failing `allOf` branch fails the
    /// schema anyway, so including it cannot change that answer, but it can drop errors.
    fn static_evaluated(&self) -> Option<&StaticEvaluated> {
        self.static_evaluated
            .get_or_init(|| {
                let mut evaluated = StaticEvaluated::default();
                PropertyValidators::collect_static(
                    &self.graph,
                    self.root,
                    true,
                    &mut evaluated,
                    &mut AHashSet::new(),
                )
                .then_some(evaluated)
            })
            .as_ref()
    }

    /// The same set the walk would build, so callers may also report the failing properties.
    fn static_evaluated_exact(&self) -> Option<&StaticEvaluated> {
        self.static_evaluated()
            .filter(|evaluated| !evaluated.verdict_only)
    }
}

impl UnevaluatedPropertiesValidator {
    pub(crate) fn compile<'a, F: Json>(
        ctx: &'a compiler::Context<F>,
        parent: &'a Map<String, Value>,
    ) -> CompilationResult<'a, F> {
        let mut graph = Builder::default();
        let root = compile_markers(ctx, parent, &mut graph)?;
        let graph = graph.finish();

        Ok(Box::new(UnevaluatedPropertiesValidator {
            location: ctx.location().join("unevaluatedProperties"),
            graph,
            root,
            static_evaluated: OnceLock::new(),
        }))
    }
}

impl<F: Json> Validate<F> for UnevaluatedPropertiesValidator<F> {
    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if let Some(object) = instance.as_object() {
            if let Some(evaluated) = self.static_evaluated_exact() {
                if evaluated.saturated {
                    return Ok(());
                }
                let mut unevaluated = Vec::new();
                for (property, value) in object.members() {
                    if evaluated.covers(property.as_ref(), ctx, |schema_path| {
                        MatchSite::located(schema_path, tracker, location)
                    }) {
                        continue;
                    }
                    match &self.graph[self.root].unevaluated {
                        Some(schema) if schema.is_valid(&value, ctx) => {}
                        _ => unevaluated.push(property.as_ref().to_owned()),
                    }
                }
                if unevaluated.is_empty() {
                    return Ok(());
                }
                return Err(ValidationError::unevaluated_properties(
                    self.location.clone(),
                    crate::paths::capture_evaluation_path(tracker, &self.location),
                    location.into(),
                    instance.lazy_value(),
                    unevaluated,
                ));
            }
            let mut evaluated = AHashSet::with_capacity(object.len());

            // Mark all evaluated properties
            PropertyValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut evaluated,
                ctx,
                false,
            );

            // Early return if all properties are evaluated
            if evaluated.len() == object.len() {
                return Ok(());
            }

            // Check for unevaluated properties
            let mut unevaluated = Vec::new();
            for (property, value) in object.members() {
                if evaluated.contains(property.as_ref()) {
                    continue;
                }
                // Check against unevaluatedProperties schema
                if let Some(unevaluated_schema) = &self.graph[self.root].unevaluated {
                    if !unevaluated_schema.is_valid(&value, ctx) {
                        unevaluated.push(property.as_ref().to_owned());
                    }
                } else {
                    // No unevaluatedProperties schema means false (reject all)
                    unevaluated.push(property.as_ref().to_owned());
                }
            }

            if !unevaluated.is_empty() {
                return Err(ValidationError::unevaluated_properties(
                    self.location.clone(),
                    crate::paths::capture_evaluation_path(tracker, &self.location),
                    location.into(),
                    instance.lazy_value(),
                    unevaluated,
                ));
            }
        }
        Ok(())
    }

    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        if let Some(object) = instance.as_object() {
            if let Some(evaluated) = self.static_evaluated() {
                if evaluated.saturated {
                    return true;
                }
                for (property, value) in object.members() {
                    if evaluated.covers(property.as_ref(), ctx, MatchSite::schema) {
                        continue;
                    }
                    match &self.graph[self.root].unevaluated {
                        Some(schema) if schema.is_valid(&value, ctx) => {}
                        _ => return false,
                    }
                }
                return true;
            }
            let mut evaluated = AHashSet::with_capacity(object.len());
            PropertyValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut evaluated,
                ctx,
                false,
            );

            // Early return if all properties are evaluated
            if evaluated.len() == object.len() {
                return true;
            }

            for (property, value) in object.members() {
                if evaluated.contains(property.as_ref()) {
                    continue;
                }
                if let Some(unevaluated_schema) = &self.graph[self.root].unevaluated {
                    if !unevaluated_schema.is_valid(&value, ctx) {
                        return false;
                    }
                } else {
                    return false;
                }
            }
        }
        true
    }

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        if let Some(object) = instance.as_object() {
            let mut evaluated = AHashSet::with_capacity(object.len());
            PropertyValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut evaluated,
                ctx,
                false,
            );
            let mut children = ChildList::default();
            let mut unevaluated = Vec::new();
            let mut invalid = false;
            let mut applied = Vec::new();

            for (property, value) in object.members() {
                if evaluated.contains(property.as_ref()) {
                    continue;
                }
                applied.push(property.as_ref().to_owned());
                if let Some(validator) = &self.graph[self.root].unevaluated {
                    let child = validator.evaluate_instance_below(
                        &value,
                        &location.push(property.as_ref()),
                        tracker,
                        ctx,
                    );
                    if !child.valid {
                        invalid = true;
                        unevaluated.push(property.as_ref().to_owned());
                    }
                    children.push(&mut ctx.arena, child);
                } else {
                    invalid = true;
                    unevaluated.push(property.as_ref().to_owned());
                }
            }

            let mut errors = Vec::new();
            if !unevaluated.is_empty() {
                errors.push(ErrorDescription::from_validation_error(
                    &ValidationError::unevaluated_properties(
                        self.location.clone(),
                        crate::paths::capture_evaluation_path(tracker, &self.location),
                        location.into(),
                        instance.lazy_value(),
                        unevaluated,
                    ),
                ));
            }

            if invalid {
                EvaluationResult::Invalid {
                    errors,
                    children,
                    annotations: None,
                }
            } else {
                EvaluationResult::Valid {
                    annotations: Some(Annotations::new(Value::from(applied))),
                    children,
                }
            }
        } else {
            EvaluationResult::valid_empty()
        }
    }
}

pub(crate) fn compile<'a, F: Json>(
    ctx: &'a compiler::Context<F>,
    parent: &'a Map<String, Value>,
    _: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    Some(UnevaluatedPropertiesValidator::compile(ctx, parent))
}

#[cfg(test)]
mod tests {
    fn audit_graph(schema: &Value) -> (super::Graph<super::PropertyValidators>, super::MarkerId) {
        let uri = "https://example.test/schema";
        let registry = crate::Registry::new()
            .add(uri, schema)
            .unwrap()
            .prepare()
            .unwrap();
        let options = crate::options();
        let draft = referencing::Draft::Draft202012;
        let ctx = crate::compiler::Context::new(
            &options,
            registry.resolver(referencing::uri::from_str(uri).unwrap()),
            registry.find_vocabularies(draft, schema),
            draft,
            crate::paths::Location::new(),
        );
        let root = ctx.lookup("#").unwrap();
        let mut builder = super::Builder::default();
        let id = super::compile_markers(&ctx, root.contents().as_object().unwrap(), &mut builder)
            .unwrap();
        (builder.finish(), id)
    }

    #[test]
    fn audit_diamond_compiles_one_marker_per_schema_position() {
        const DEPTH: usize = 12;
        let mut definitions = serde_json::Map::new();
        definitions.insert("d0".to_owned(), json!({"properties":{"x":true}}));
        for i in 1..=DEPTH {
            let reference = format!("#/$defs/d{}", i - 1);
            definitions.insert(
                format!("d{i}"),
                json!({"allOf":[{"$ref":reference},{"$ref":reference}]}),
            );
        }
        let schema = json!({"$defs":definitions,"$ref":format!("#/$defs/d{DEPTH}"),"unevaluatedProperties":false});
        let (graph, _) = audit_graph(&schema);
        // Root + DEPTH+1 distinct targets + two branch positions per level.
        assert_eq!(graph.len(), 3 * DEPTH + 2);
        assert!(crate::validator_for(&schema)
            .unwrap()
            .is_valid(&json!({"x":1})));
    }

    #[test]
    fn audit_static_wide_coverage_visits_each_node_once() {
        const WIDTH: usize = 256;
        let all: Vec<_> = (0..WIDTH)
            .map(|n| json!({"properties":{(format!("x{n}")):true}}))
            .collect();
        let schema = json!({"allOf":all,"unevaluatedProperties":false});
        let (graph, root) = audit_graph(&schema);
        let mut visited = ahash::AHashSet::new();
        let mut static_evaluated = super::StaticEvaluated::default();
        assert!(super::PropertyValidators::collect_static(
            &graph,
            root,
            true,
            &mut static_evaluated,
            &mut visited
        ));
        assert_eq!(visited.len(), WIDTH + 1);
        assert_eq!(static_evaluated.names.len(), WIDTH);
    }

    #[test]
    fn audit_foreign_reference_does_not_affect_coverage() {
        for (draft, foreign) in [
            (
                "https://json-schema.org/draft/2019-09/schema",
                "$dynamicRef",
            ),
            (
                "https://json-schema.org/draft/2020-12/schema",
                "$recursiveRef",
            ),
        ] {
            for pointer in ["#/$defs/t", "#/$defs/missing"] {
                let schema = json!({
                    "$schema": draft, "$defs": {"t": {"properties":{"a":true}}},
                    (foreign): pointer, "unevaluatedProperties": false
                });
                let validator = crate::validator_for(&schema).expect("inactive ref is ignored");
                assert!(!validator.is_valid(&json!({"a":1})), "{draft}: {pointer}");
            }
        }
    }

    #[test]
    fn audit_referenced_unevaluated_uses_target_vocabulary() {
        let meta_uri = "https://example.test/meta";
        let target_uri = "https://example.test/target";
        let meta = json!({
            "$id": meta_uri, "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$vocabulary": {
                "https://json-schema.org/draft/2020-12/vocab/core": true,
                "https://json-schema.org/draft/2020-12/vocab/applicator": true,
                "https://json-schema.org/draft/2020-12/vocab/validation": true
            }
        });
        let target = json!({"$id": target_uri, "$schema": meta_uri, "unevaluatedProperties":{"type":"integer"}});
        let registry = crate::Registry::new()
            .add(meta_uri, &meta)
            .unwrap()
            .add(target_uri, &target)
            .unwrap()
            .prepare()
            .unwrap();
        let root = json!({"$ref":target_uri, "unevaluatedProperties":false});
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        assert!(!validator.is_valid(&json!({"a":1})));
    }

    #[test]
    fn audit_legacy_ref_siblings_do_not_evaluate() {
        let uri = "https://example.test/legacy";
        let target = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"target":{}}, "$ref":"#/definitions/target", "properties":{"a":true},
            "if": {}, "then": {"properties":{"a":true}}
        });
        let registry = crate::Registry::new()
            .add(uri, &target)
            .unwrap()
            .prepare()
            .unwrap();
        let root = json!({"$ref":uri, "unevaluatedProperties":false});
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        let instance = json!({"a":1});
        assert!(!validator.is_valid(&instance));
        assert_eq!(validator.iter_errors(&instance).count(), 1);
    }

    #[test]
    fn audit_boolean_one_of_counts_all_matches() {
        for (branch, expected) in [(true, false), (false, true)] {
            let schema =
                json!({"oneOf":[branch, {"properties":{"a":true}}], "unevaluatedProperties":false});
            let validator = crate::validator_for(&schema).unwrap();
            let instance = json!({"a":1});
            assert_eq!(validator.is_valid(&instance), expected);
            assert_eq!(
                validator
                    .iter_errors(&instance)
                    .any(|e| e.schema_path().as_str() == "/unevaluatedProperties"),
                !expected
            );
            assert_eq!(
                validator
                    .evaluate(&instance)
                    .iter_errors()
                    .any(|e| e.schema_location == "/unevaluatedProperties"),
                !expected
            );
        }
    }

    #[test]
    fn audit_successful_keyword_annotation_reaches_all_outputs() {
        let instance = json!({"a":1,"b":2});
        let expected = json!(["b"]);
        fn contains(unit: &Value, expected: &Value) -> bool {
            (unit["evaluationPath"] == "/unevaluatedProperties" && &unit["annotations"] == expected)
                || unit["details"]
                    .as_array()
                    .is_some_and(|children| children.iter().any(|child| contains(child, expected)))
        }
        for schema in [json!(true), json!({"type":"integer"})] {
            let schema = json!({"properties":{"a":true}, "unevaluatedProperties":schema});
            let validator = crate::validator_for(&schema).unwrap();
            let result = validator.evaluate(&instance);
            assert!(result.flag().valid);
            assert_eq!(
                result
                    .iter_annotations()
                    .find(|a| a.schema_location == "/unevaluatedProperties")
                    .map(|a| a.annotations.value()),
                Some(&expected)
            );
            assert!(contains(
                &serde_json::to_value(result.list()).unwrap(),
                &expected
            ));
            assert!(contains(
                &serde_json::to_value(result.hierarchical()).unwrap(),
                &expected
            ));
        }
    }

    struct CoverageProbe(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl<'i> crate::Keyword<'i> for CoverageProbe {
        fn validate(&self, value: &'i Value) -> Result<(), crate::ValidationError<'i>> {
            if self.is_valid(value) {
                Ok(())
            } else {
                Err(crate::ValidationError::custom("probe rejected the value"))
            }
        }

        fn is_valid(&self, value: &'i Value) -> bool {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            value.is_i64()
        }
    }

    #[test]
    fn audit_own_subschema_runs_once_on_uncovered_values() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let schema = json!({"anyOf":[{"properties":{"a":true}}, false], "unevaluatedProperties":{"probe":true}});
        let validator = crate::options()
            .with_keyword("probe", move |_, _, _| {
                Ok(Box::new(CoverageProbe(Arc::clone(&counter))))
            })
            .build(&schema)
            .unwrap();
        let rejected = json!({"a":"covered","b":"first","c":"second"});
        assert!(!validator.is_valid(&rejected));
        assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
        assert!(validator.validate(&rejected).is_err());
        assert_eq!(calls.swap(0, Ordering::Relaxed), 2);
        assert!(validator.is_valid(&json!({"a":"covered","b":2})));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn audit_shared_target_keeps_each_scope() {
        let a = "https://example.test/a";
        let b = "https://example.test/b";
        let common = "https://example.test/common";
        let fallback = "https://example.test/fallback";
        let root = json!({"allOf":[{"$ref":a},{"$ref":b}], "unevaluatedProperties":false});
        let scope = |covers: Value| {
            json!({
                "$defs":{"choice":{"$dynamicAnchor":"slot","properties":covers}},
                "$ref":common
            })
        };
        let schema_a = scope(json!({"a":true}));
        let schema_b = scope(json!({"b":true}));
        let dynamic = json!({"$dynamicRef":"https://example.test/fallback#slot"});
        let anchor = json!({"$dynamicAnchor":"slot"});
        let registry = crate::Registry::new()
            .add(a, &schema_a)
            .unwrap()
            .add(b, &schema_b)
            .unwrap()
            .add(common, &dynamic)
            .unwrap()
            .add(fallback, &anchor)
            .unwrap()
            .prepare()
            .unwrap();
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        let covered = json!({"a":1,"b":2});
        assert!(validator.is_valid(&covered));
        assert!(validator.validate(&covered).is_ok());
        assert!(validator.evaluate(&covered).flag().valid);
        assert!(!validator.is_valid(&json!({"a":1,"b":2,"c":3})));
    }

    #[test]
    fn audit_schema_dependencies_export_coverage() {
        let uri = "https://example.test/legacy";
        let legacy = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "properties":{"trigger":true},
            "dependencies":{"trigger":{"properties":{"a":true}}}
        });
        let root = json!({"$ref":uri,"unevaluatedProperties":false});
        let registry = crate::Registry::new()
            .add(uri, &legacy)
            .unwrap()
            .prepare()
            .unwrap();
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        assert!(validator.is_valid(&json!({"trigger":1, "a":2})));
        assert!(!validator.is_valid(&json!({"a":2})));
    }

    use crate::error::ValidationErrorKind;
    use serde_json::{json, Value};
    use test_case::test_case;

    fn errors(schema: &Value, instance: &Value) -> Vec<(String, String, String)> {
        let validator = crate::validator_for(schema).expect("schema compiles");
        validator
            .iter_errors(instance)
            .map(|error| {
                (
                    error.instance_path().as_str().to_owned(),
                    error.evaluation_path().as_str().to_owned(),
                    error.to_string(),
                )
            })
            .collect()
    }

    /// `is_valid`, `iter_errors`, `evaluate()` validity and `evaluate()` errors, each error as
    /// a (schema location, message) pair.
    type Outcome = (bool, Vec<(String, String)>, bool, Vec<(String, String)>);

    fn errors_and_evaluation(schema: &Value, instance: &Value) -> Outcome {
        let validator = crate::validator_for(schema).expect("schema compiles");
        let errors = validator
            .iter_errors(instance)
            .map(|error| {
                (
                    error.evaluation_path().as_str().to_owned(),
                    error.to_string(),
                )
            })
            .collect();
        let evaluation = validator.evaluate(instance);
        let evaluation_errors = evaluation
            .iter_errors()
            .map(|entry| (entry.schema_location.to_owned(), entry.error.to_string()))
            .collect();
        (
            validator.is_valid(instance),
            errors,
            evaluation.flag().valid,
            evaluation_errors,
        )
    }

    const A_UNEXPECTED: &[(&str, &str)] = &[(
        "/unevaluatedProperties",
        "Unevaluated properties are not allowed ('a' was unexpected)",
    )];

    // Boolean and empty subschemas evaluate nothing; the branches they select still do
    #[test_case(&json!({"if": true, "then": {"properties": {"a": {}}}}), &[]; "if true with then")]
    #[test_case(&json!({"if": false, "else": {"properties": {"a": {}}}}), &[]; "if false with else")]
    #[test_case(&json!({"if": true, "else": {"properties": {"a": {}}}}), A_UNEXPECTED; "if true with else only")]
    #[test_case(&json!({"if": false, "then": {"properties": {"a": {}}}}), A_UNEXPECTED; "if false with then only")]
    #[test_case(&json!({"if": true, "then": true}), A_UNEXPECTED; "if true with then true")]
    #[test_case(&json!({"if": {}, "then": {"properties": {"a": {}}}}), &[]; "if empty with then")]
    #[test_case(&json!({"if": true, "then": {"if": false, "else": {"properties": {"a": {}}}}}), &[]; "nested boolean if")]
    #[test_case(&json!({"$defs": {"d": {"properties": {"a": {}}}}, "if": true, "then": {"$ref": "#/$defs/d"}}), &[]; "if true with then ref")]
    #[test_case(&json!({"allOf": [true]}), A_UNEXPECTED; "allOf true")]
    #[test_case(&json!({"allOf": [true, {"properties": {"a": {}}}]}), &[]; "allOf true and object")]
    #[test_case(&json!({"anyOf": [true, {"properties": {"a": {}}}]}), &[]; "anyOf true and object")]
    #[test_case(&json!({"oneOf": [true, {"required": ["b"], "properties": {"a": {}}}]}), A_UNEXPECTED; "oneOf true and failing object")]
    #[test_case(&json!({"oneOf": [false, {"properties": {"a": {}}}]}), &[]; "oneOf false and object")]
    #[test_case(&json!({"dependentSchemas": {"a": true}}), A_UNEXPECTED; "dependentSchemas true")]
    #[test_case(&json!({"dependentSchemas": {"a": {"properties": {"a": {}}}, "b": true}}), &[]; "dependentSchemas object and true")]
    #[test_case(&json!({"not": false}), A_UNEXPECTED; "not false")]
    #[test_case(&json!({"$defs": {"t": true}, "$ref": "#/$defs/t"}), A_UNEXPECTED; "ref to true")]
    #[test_case(&json!({"properties": {"a": true}}), &[]; "properties true")]
    #[test_case(&json!({"patternProperties": {"^a": true}}), &[]; "patternProperties true")]
    #[test_case(&json!({"additionalProperties": true}), &[]; "additionalProperties true")]
    fn boolean_subschemas(applicator: &Value, expected: &[(&str, &str)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(location, message)| ((*location).to_owned(), (*message).to_owned()))
            .collect();
        // `evaluate()` also lists the `false` subschema rejecting the unevaluated value
        let mut evaluation_expected = expected.clone();
        if !expected.is_empty() {
            evaluation_expected.push((
                "/unevaluatedProperties".to_owned(),
                "False schema does not allow 1".to_owned(),
            ));
        }
        for draft in [
            "https://json-schema.org/draft/2019-09/schema",
            "https://json-schema.org/draft/2020-12/schema",
        ] {
            let mut schema = json!({"$schema": draft, "unevaluatedProperties": false});
            schema
                .as_object_mut()
                .expect("object schema")
                .extend(applicator.as_object().expect("object applicator").clone());
            assert_eq!(
                errors_and_evaluation(&schema, &json!({"a": 1})),
                (
                    expected.is_empty(),
                    expected.clone(),
                    expected.is_empty(),
                    evaluation_expected.clone()
                ),
                "{draft}"
            );
        }
    }

    fn recursive_child(draft: &str, reference: &str) -> Value {
        json!({
            "$schema": draft,
            "$defs": {
                "R": {
                    "properties": {
                        "foo": {"type": "integer"},
                        "child": {reference: "#", "unevaluatedProperties": false}
                    }
                }
            },
            "$ref": "#/$defs/R"
        })
    }

    // The reference beside the keyword evaluates the properties of the node it points to
    #[test_case("https://json-schema.org/draft/2019-09/schema", "$recursiveRef", &json!({"child": {"foo": 1}}), &[]; "2019-09 declared property")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", "$recursiveRef", &json!({"child": {"child": {"foo": 1}}}), &[]; "2019-09 nested declared property")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", "$recursiveRef", &json!({"child": {"bar": 1}}), &[("/child", "/$ref/properties/child/unevaluatedProperties", "Unevaluated properties are not allowed ('bar' was unexpected)")]; "2019-09 undeclared property")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", "$recursiveRef", &json!({"child": {"child": {"bar": 1}}}), &[("/child/child", "/$ref/properties/child/$recursiveRef/$ref/properties/child/unevaluatedProperties", "Unevaluated properties are not allowed ('bar' was unexpected)")]; "2019-09 nested undeclared property")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", "$recursiveRef", &json!({"child": {"foo": "x"}}), &[("/child/foo", "/$ref/properties/child/$recursiveRef/$ref/properties/foo/type", r#""x" is not of type "integer""#)]; "2019-09 declared property of the wrong type")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", "$dynamicRef", &json!({"child": {"foo": 1}}), &[]; "2020-12 declared property")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", "$dynamicRef", &json!({"child": {"bar": 1}}), &[("/child", "/$ref/properties/child/unevaluatedProperties", "Unevaluated properties are not allowed ('bar' was unexpected)")]; "2020-12 undeclared property")]
    fn reference_to_root_evaluates_the_root_properties(
        draft: &str,
        reference: &str,
        instance: &Value,
        expected: &[(&str, &str, &str)],
    ) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(instance_path, evaluation_path, message)| {
                (
                    (*instance_path).to_owned(),
                    (*evaluation_path).to_owned(),
                    (*message).to_owned(),
                )
            })
            .collect();
        assert_eq!(
            errors(&recursive_child(draft, reference), instance),
            expected
        );
    }

    #[test]
    fn evaluated_keys_across_ref_use_target_applicator_vocabulary() {
        let meta = json!({
            "$id": "json-schema:///meta/optional-applicator",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$vocabulary": {
                "https://json-schema.org/draft/2020-12/vocab/core": true,
                "https://json-schema.org/draft/2020-12/vocab/applicator": false,
                "https://json-schema.org/draft/2020-12/vocab/validation": true,
                "https://json-schema.org/draft/2020-12/vocab/unevaluated": true
            }
        });
        let target = json!({
            "$id": "https://example.com/t",
            "$schema": "json-schema:///meta/optional-applicator",
            "$defs": {"x": {"properties": {"a": {}}}}
        });
        let root = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "allOf": [{"$ref": "https://example.com/t#/$defs/x"}],
            "unevaluatedProperties": false
        });
        let registry = crate::Registry::new()
            .add("json-schema:///meta/optional-applicator", &meta)
            .unwrap()
            .add("https://example.com/t", &target)
            .unwrap()
            .prepare()
            .unwrap();
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        assert!(validator.is_valid(&json!({"a": 1})));
        assert!(!validator.is_valid(&json!({"uncovered": 1})));
    }

    #[test]
    fn dynamic_ref_cycle_does_not_overflow() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root",
            "$dynamicAnchor": "node",
            "type": "object",
            "$dynamicRef": "#node",
            "unevaluatedProperties": false
        });

        let validator = crate::options().build(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!({})));
    }

    // A `$ref` cycle back to the node evaluates exactly what the node evaluates
    #[test_case(&json!({"$ref": "#"}); "self reference")]
    #[test_case(&json!({"$id": "https://example.com/root.json", "$ref": "https://example.com/root.json"}); "self through id")]
    #[test_case(&json!({"allOf": [{"$ref": "#"}]}); "self through allOf")]
    #[test_case(&json!({"if": {"$ref": "#"}}); "self through if")]
    #[test_case(&json!({"dependentSchemas": {"a": {"$ref": "#"}}}); "self through dependentSchemas")]
    #[test_case(&json!({"$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"}); "mutually recursive definitions")]
    #[test_case(&json!({"$defs": {"a": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"}); "self recursive definition")]
    fn ref_cycle_evaluates_what_the_node_evaluates(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "properties": {"a": true},
            "unevaluatedProperties": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!({"a": 1})));
        assert!(!validator.is_valid(&json!({"b": 1})));
    }

    // The keyword inside a recursive definition sees the definition's own properties
    #[test]
    fn ref_cycle_inside_definition_evaluates_the_definition() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "node": {
                    "properties": {"child": {"$ref": "#/$defs/node"}},
                    "allOf": [{"$ref": "#/$defs/node"}],
                    "unevaluatedProperties": false
                }
            },
            "$ref": "#/$defs/node"
        });

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!({"child": {"child": {}}})));
        assert!(!validator.is_valid(&json!({"child": {"other": 1}})));
    }

    #[test]
    fn properties_do_not_evaluate_without_applicator_vocabulary() {
        let meta = json!({
            "$id": "json-schema:///meta/no-applicator",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$vocabulary": {
                "https://json-schema.org/draft/2020-12/vocab/core": true,
                "https://json-schema.org/draft/2020-12/vocab/validation": true,
                "https://json-schema.org/draft/2020-12/vocab/unevaluated": true,
                "https://json-schema.org/draft/2020-12/vocab/format-annotation": true
            }
        });
        let registry = crate::Registry::new()
            .add("json-schema:///meta/no-applicator", &meta)
            .expect("resource accepted")
            .prepare()
            .expect("registry build failed");
        let schema = json!({
            "$schema": "json-schema:///meta/no-applicator",
            "properties": {"a": {"type": "integer"}},
            "unevaluatedProperties": false
        });
        let validator = crate::options()
            .with_registry(&registry)
            .build(&schema)
            .expect("schema compiles");
        assert!(validator.is_valid(&json!({})));
        assert!(!validator.is_valid(&json!({"a": 1})));
        assert!(!validator.is_valid(&json!({"b": 2})));
    }

    #[test]
    fn dynamic_ref_cycle_via_all_of_does_not_overflow() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root",
            "$dynamicAnchor": "node",
            "type": "object",
            "allOf": [{ "$dynamicRef": "#node" }],
            "unevaluatedProperties": false
        });

        let validator = crate::options().build(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!({})));
    }

    #[test]
    fn recursive_ref_preserves_unevaluated_properties() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2019-09/schema",
            "$id": "https://example.com/root",
            "$recursiveAnchor": true,
            "type": "object",
            "properties": {
                "child": {
                    "type": "object",
                    "properties": {
                        "child": { "$recursiveRef": "#" }
                    },
                    "unevaluatedProperties": false
                }
            },
            "unevaluatedProperties": false
        });

        let validator = crate::options().build(&schema).expect("schema compiles");

        let valid = json!({"child": {"child": {}}});
        assert!(
            validator.is_valid(&valid),
            "expected recursive schema without extras to be valid"
        );

        let invalid = json!({"child": {"child": {"unexpected": 1}}});
        assert!(
            !validator.is_valid(&invalid),
            "unexpected properties should be rejected"
        );

        let errors: Vec<_> = validator.iter_errors(&invalid).collect();
        assert!(
            errors.iter().any(|err| matches!(
                err.kind(),
                ValidationErrorKind::UnevaluatedProperties { .. }
            )),
            "expected unevaluatedProperties error, got {errors:?}"
        );
    }

    #[test_case(&json!({"allOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "allOf")]
    #[test_case(&json!({"anyOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "anyOf")]
    #[test_case(&json!({"oneOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "oneOf")]
    #[test_case(&json!({"if": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "if branch")]
    #[test_case(&json!({"if": {}, "then": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "then branch")]
    #[test_case(&json!({"if": {"not": {}}, "else": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "else branch")]
    #[test_case(&json!({"dependentSchemas": {"a": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}}); "dependentSchemas")]
    fn subresource_id_resolves_relative_reference_against_its_own_base(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.json",
            "$defs": {
                "reachable_through_the_branch_id": {
                    "$id": "https://example.com/nested/target.json",
                    "properties": {"a": {"type": "string"}}
                },
                "reachable_through_the_root_id": {
                    "$id": "https://example.com/target.json",
                    "properties": {"b": {"type": "integer"}}
                }
            },
            "unevaluatedProperties": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!({"a": "x"})));
        assert!(!validator.is_valid(&json!({"b": 1})));
    }

    #[test_case(&json!({"allOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "allOf")]
    #[test_case(&json!({"anyOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "anyOf")]
    #[test_case(&json!({"oneOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "oneOf")]
    #[test_case(&json!({"if": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "if branch")]
    #[test_case(&json!({"if": {}, "then": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "then branch")]
    #[test_case(&json!({"if": {"not": {}}, "else": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "else branch")]
    #[test_case(&json!({"dependentSchemas": {"a": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}}); "dependentSchemas")]
    fn subresource_id_keeps_the_schema_compilable(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.json",
            "$defs": {
                "target": {
                    "$id": "https://example.com/nested/target.json",
                    "properties": {"a": {"type": "string"}}
                }
            },
            "unevaluatedProperties": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        crate::validator_for(&schema).expect("schema compiles");
    }

    fn messages(validator: &crate::Validator, instance: &Value) -> Vec<String> {
        validator
            .iter_errors(instance)
            .map(|error| error.to_string())
            .collect()
    }

    fn beside_unevaluated(wrapping: &str, pattern_properties: &Value) -> Value {
        let inner = json!({"patternProperties": pattern_properties});
        match wrapping {
            "direct" => {
                json!({"patternProperties": pattern_properties, "unevaluatedProperties": false})
            }
            "allOf" => json!({"allOf": [inner], "unevaluatedProperties": false}),
            "$ref" => {
                json!({"$defs": {"t": inner}, "$ref": "#/$defs/t", "unevaluatedProperties": false})
            }
            "then" => json!({"if": {}, "then": inner, "unevaluatedProperties": false}),
            _ => unreachable!("unknown wrapping"),
        }
    }

    // Exceeds the engines' default size limit
    const LARGE_PATTERN: &str = r"^\p{L}{300}$";

    #[test_case(true, "direct")]
    #[test_case(true, "allOf")]
    #[test_case(true, "$ref")]
    #[test_case(true, "then")]
    #[test_case(false, "direct")]
    #[test_case(false, "allOf")]
    #[test_case(false, "$ref")]
    #[test_case(false, "then")]
    fn pattern_properties_use_the_configured_size_limit(fancy: bool, wrapping: &str) {
        let schema = beside_unevaluated(wrapping, &json!({LARGE_PATTERN: {"type": "integer"}}));
        let options = if fancy {
            crate::options()
                .with_pattern_options(crate::PatternOptions::fancy_regex().size_limit(1 << 30))
        } else {
            crate::options()
                .with_pattern_options(crate::PatternOptions::regex().size_limit(1 << 30))
        };
        let validator = options.build(&schema).expect("schema compiles");

        let matched = json!({"a".repeat(300): 1});
        let unmatched = json!({"b": 1});
        assert_eq!(
            (
                validator.is_valid(&matched),
                messages(&validator, &matched),
                validator.is_valid(&unmatched),
                messages(&validator, &unmatched),
            ),
            (
                true,
                Vec::<String>::new(),
                false,
                vec!["Unevaluated properties are not allowed ('b' was unexpected)".to_owned()],
            )
        );
    }

    // Whether the key matches decides the error, except under `allOf`, whose failing branch
    // evaluates nothing either way
    #[test_case(
        "direct",
        "Error executing regex: Max limit for backtracking count exceeded"
    )]
    #[test_case(
        "allOf",
        "Unevaluated properties are not allowed ('abc' was unexpected)"
    )]
    #[test_case(
        "$ref",
        "Error executing regex: Max limit for backtracking count exceeded"
    )]
    #[test_case(
        "then",
        "Error executing regex: Max limit for backtracking count exceeded"
    )]
    fn pattern_properties_use_the_configured_backtrack_limit(wrapping: &str, expected: &str) {
        let schema = beside_unevaluated(wrapping, &json!({"(?<=ab)c": {"type": "integer"}}));
        let validator = crate::options()
            .with_pattern_options(crate::PatternOptions::fancy_regex().backtrack_limit(1))
            .build(&schema)
            .expect("schema compiles");

        let instance = json!({"abc": "x"});
        assert_eq!(
            (
                validator.is_valid(&instance),
                messages(&validator, &instance)
            ),
            (false, vec![expected.to_owned()])
        );
        let error = validator.validate(&instance).unwrap_err();
        assert_eq!(
            error.keyword(),
            if wrapping == "allOf" { "unevaluatedProperties" } else { "patternProperties" }
        );
    }

    #[test]
    fn malformed() {
        crate::tests_util::assert_compile_error(
            &json!({"unevaluatedProperties": 5}),
            "5 is not of types \"boolean\", \"object\"",
            "/unevaluatedProperties",
        );
    }

    // A cycle back to the root through a nested resource validates as it does without that resource
    #[test_case("$ref", &json!({}), true; "ref empty")]
    #[test_case("$ref", &json!({"x": 1}), true; "ref integer property")]
    #[test_case("$ref", &json!({"x": "a"}), false; "ref string property")]
    #[test_case("$dynamicRef", &json!({}), true; "dynamic ref empty")]
    #[test_case("$dynamicRef", &json!({"x": 1}), true; "dynamic ref integer property")]
    #[test_case("$dynamicRef", &json!({"x": "a"}), false; "dynamic ref string property")]
    fn ref_cycle_across_resources(reference: &str, instance: &Value, expected: bool) {
        let schema = |branch_id: Option<&str>| {
            let mut branch = json!({reference: "https://a.com", "unevaluatedProperties": false});
            if let Some(id) = branch_id {
                branch["$id"] = json!(id);
            }
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$id": "https://a.com",
                "anyOf": [branch],
                "unevaluatedProperties": {"type": "integer"}
            })
        };
        let without_resource = crate::validator_for(&schema(None)).expect("schema compiles");

        let validator =
            crate::validator_for(&schema(Some("https://b.com"))).expect("schema compiles");

        assert_eq!(validator.is_valid(instance), expected);
        assert_eq!(validator.validate(instance).is_ok(), expected);
        assert_eq!(without_resource.is_valid(instance), expected);
    }

    // Each subschema carries its own `unevaluatedProperties` and refers back to the root, which
    // reaches the subschema again through a keyword that is not an allOf/anyOf/oneOf branch.
    #[test_case(&json!({"additionalProperties": {"$ref": "#", "unevaluatedProperties": {}}}); "additional properties")]
    #[test_case(&json!({"patternProperties": {"^x": {"$ref": "#", "unevaluatedProperties": false}}}); "pattern properties")]
    #[test_case(&json!({"if": {"$ref": "#", "unevaluatedProperties": {}}}); "if")]
    #[test_case(&json!({"dependentSchemas": {"a": {"$ref": "#", "unevaluatedProperties": {}}}}); "dependent schemas")]
    #[test_case(&json!({"unevaluatedProperties": {"$ref": "#", "unevaluatedProperties": {}}}); "the keyword itself")]
    #[test_case(&json!({"unevaluatedProperties": {"items": {"unevaluatedProperties": {}, "$ref": "#"}}}); "through a plain subschema")]
    fn coverage_subschema_that_refers_to_an_ancestor_compiles(schema: &Value) {
        let validator = crate::validator_for(schema).expect("schema compiles");
        for instance in [json!({"b": 1}), json!({"a": {"a": 1}})] {
            assert!(validator.is_valid(&instance), "{instance}");
            assert_eq!(validator.iter_errors(&instance).count(), 0, "{instance}");
        }
    }

    #[test]
    fn coverage_subschema_that_refers_to_an_ancestor_still_constrains() {
        let schema =
            json!({"patternProperties": {"^x": {"$ref": "#", "unevaluatedProperties": false}}});
        let validator = crate::validator_for(&schema).expect("schema compiles");
        assert!(validator.is_valid(&json!({"b": 1})));
        assert!(validator.is_valid(&json!({"xa": {"xb": {}}})));
        assert!(!validator.is_valid(&json!({"xa": {"b": {}}})));
        assert_eq!(validator.iter_errors(&json!({"xa": {"b": {}}})).count(), 1);
    }
}

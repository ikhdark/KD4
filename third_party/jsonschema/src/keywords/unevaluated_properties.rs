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

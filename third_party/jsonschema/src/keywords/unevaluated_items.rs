//! Implementation of the `unevaluatedItems` keyword.
//!
//! This keyword validates array items that were not evaluated by other keywords like
//! `items`, `prefixItems`, `contains`, or nested schemas in combinators (`allOf`, `anyOf`, `oneOf`),
//! conditionals, and references.
//!
//! Coverage is compiled into an arena of shared nodes, including non-owning back edges.
use referencing::Draft;
use serde_json::{Map, Value};
use std::{
    fmt,
};

use crate::{
    compiler,
    evaluation::{Annotations, ChildList, ErrorDescription},
    node::SchemaNode,
    paths::{LazyLocation, Location, RefTracker},
    validator::{EvaluationResult, Validate, ValidationContext},
    Array, Json, Node, SerdeJson, ValidationError,
};

use super::{
    unevaluated_shared::{self as shared, Active, Builder, Graph, MarkerId},
    CompilationResult,
};

/// Holds compiled validators for items evaluation in unevaluatedItems.
/// This structure is built during schema compilation and used during validation.
pub(crate) struct ItemsValidators<F: Json = SerdeJson> {
    /// Validator from "unevaluatedItems" keyword itself
    unevaluated: Option<SchemaNode<F>>,
    /// Validator from "contains" keyword
    contains: Option<SchemaNode<F>>,
    /// Reference validators from "$ref" keyword
    /// Arena index, including for circular references
    ref_: Option<MarkerId>,
    /// Reference validators from "$dynamicRef" keyword (Draft 2020-12+)
    /// Arena index, including for circular references
    dynamic_ref: Option<MarkerId>,
    /// Validators from "$recursiveRef" keyword (Draft 2019-09 only)
    recursive_ref: Option<MarkerId>,
    /// Items limit - for Draft 2019-09 "items" keyword behavior
    /// If present, marks first N items as evaluated
    items_limit: Option<usize>,
    /// Items schema present - for Draft 2020-12+ "items" keyword
    /// If true, marks ALL items as evaluated
    items_all: bool,
    /// Prefix items count - from "prefixItems" keyword
    prefix_items: Option<usize>,
    /// Conditional validators from "if/then/else" keywords
    conditional: Option<Box<ConditionalValidators<F>>>,
    /// Validators from "allOf" keyword
    all_of: Branches<F>,
    /// Validators from "anyOf" keyword
    any_of: Branches<F>,
    /// Validators from "oneOf" keyword
    one_of: Branches<F>,
}

impl<F: Json> fmt::Debug for ItemsValidators<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemsValidators").finish_non_exhaustive()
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

impl<F: Json> ItemsValidators<F> {
    /// Mark coverage for one in-place schema application.
    fn mark(
        graph: &Graph<Self>,
        id: MarkerId,
        active: &mut Active,
        instance: &F::Node<'_>,
        indexes: &mut Vec<bool>,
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
        node.mark_inner(graph, active, instance, indexes, ctx, include_unevaluated);
        if identity.is_some() {
            ctx.exit_marking();
        } else {
            active.pop();
        }
    }

    fn mark_inner(
        &self,
        graph: &Graph<Self>,
        active: &mut Active,
        instance: &F::Node<'_>,
        indexes: &mut Vec<bool>,
        ctx: &mut ValidationContext,
        include_unevaluated: bool,
    ) {
        // Early return optimization: if items marks ALL items, no need to check anything else
        if self.items_all {
            // Draft 2020-12+: items keyword marks ALL items as evaluated
            for idx in indexes.iter_mut() {
                *idx = true;
            }
            return;
        }

        for target in [self.ref_, self.recursive_ref, self.dynamic_ref]
            .into_iter()
            .flatten()
        {
            Self::mark(graph, target, active, instance, indexes, ctx, true);
        }

        // Mark items based on items/prefixItems keywords
        if let Some(limit) = self.items_limit {
            // Draft 2019-09: items (as array) marks first N items
            for idx in indexes.iter_mut().take(limit) {
                *idx = true;
            }
        }

        if let Some(limit) = self.prefix_items {
            // prefixItems marks first N items
            for idx in indexes.iter_mut().take(limit) {
                *idx = true;
            }
        }

        // Early exit if all items are already evaluated
        if indexes.iter().all(|&evaluated| evaluated) {
            return;
        }

        if let (Some(array), Some(validator)) = (instance.as_array(), &self.contains) {
            for (item, is_evaluated) in array.elements().zip(indexes.iter_mut()) {
                if !*is_evaluated && validator.is_valid(&item, ctx) {
                    *is_evaluated = true;
                }
            }
        }

        // Handle conditional
        if let Some(conditional) = &self.conditional {
            conditional.mark(graph, active, instance, indexes, ctx);
        }

        // Handle allOf - each schema that validates successfully marks items
        for (validator, item_validators) in &self.all_of {
            if let Some(id) = item_validators {
                if validator.is_valid(instance, ctx) {
                    Self::mark(graph, *id, active, instance, indexes, ctx, true);
                }
            }
        }

        // Handle anyOf - each schema that validates successfully marks items
        for (validator, item_validators) in &self.any_of {
            if let Some(id) = item_validators {
                if validator.is_valid(instance, ctx) {
                    Self::mark(graph, *id, active, instance, indexes, ctx, true);
                }
            }
        }

        // Handle oneOf - only mark if exactly one schema validates
        // Short-circuit: stop checking after finding 2 matches
        let mut match_count = 0;
        let mut matched_validators = None;
        for (node, validators) in &self.one_of {
            if node.is_valid(instance, ctx) {
                match_count += 1;
                if match_count > 1 {
                    break; // More than one match, don't mark any indexes
                }
                matched_validators = *validators;
            }
        }
        if match_count == 1 {
            if let Some(validators) = matched_validators {
                Self::mark(graph, validators, active, instance, indexes, ctx, true);
            }
        }

        // Root callers apply their own unevaluated schema exactly once after collecting coverage.
        // Nested markers propagate their own result to adjacent schemas.
        if include_unevaluated {
            if let (Some(array), Some(validator)) = (instance.as_array(), &self.unevaluated) {
                for (item, is_evaluated) in array.elements().zip(indexes.iter_mut()) {
                    if !*is_evaluated && validator.is_valid(&item, ctx) {
                        *is_evaluated = true;
                    }
                }
            }
        }
    }
}

impl<F: Json> ConditionalValidators<F> {
    fn mark(
        &self,
        graph: &Graph<ItemsValidators<F>>,
        active: &mut Active,
        instance: &F::Node<'_>,
        indexes: &mut Vec<bool>,
        ctx: &mut ValidationContext,
    ) {
        if self.condition.is_valid(instance, ctx) {
            if let Some(if_) = self.if_ {
                ItemsValidators::mark(graph, if_, active, instance, indexes, ctx, true);
            }
            if let Some(then_) = self.then_ {
                ItemsValidators::mark(graph, then_, active, instance, indexes, ctx, true);
            }
        } else if let Some(else_) = self.else_ {
            ItemsValidators::mark(graph, else_, active, instance, indexes, ctx, true);
        }
    }
}

fn compile_markers<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &'a Map<String, Value>,
    graph: &mut Builder<ItemsValidators<F>>,
) -> Result<MarkerId, ValidationError<'a>> {
    let id = match graph.reserve(ctx, parent) {
        Ok(new) => new,
        Err(existing) => return Ok(existing),
    };
    let siblings = ctx.supports_adjacent_validation() || !parent.contains_key("$ref");
    let (items_limit, items_all) = if siblings && shared::builtin(ctx, "items") {
        compile_items(ctx, parent)
    } else {
        (None, false)
    };
    let node = ItemsValidators {
        // Keep the historical 2019-09 policy: matched contains items count as evaluated
        // as in 2020-12 (2019-09 did not specify this interaction).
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
            compile_subschema(ctx, parent, "unevaluatedItems")?
        } else {
            None
        },
        // Only Draft 2020-12 counts items that `contains` matches as evaluated.
        contains: if siblings && ctx.draft() != Draft::Draft201909 {
            compile_subschema(ctx, parent, "contains")?
        } else {
            None
        },
        prefix_items: if siblings {
            shared::builtin(ctx, "prefixItems")
                .then(|| {
                    parent
                        .get("prefixItems")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                })
                .flatten()
        } else {
            None
        },
        items_limit,
        items_all,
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
    graph: &mut Builder<ItemsValidators<F>>,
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

fn compile_items<F: Json>(
    ctx: &compiler::Context<'_, F>,
    parent: &Map<String, Value>,
) -> (Option<usize>, bool) {
    let Some(schema) = parent.get("items") else {
        return (None, false);
    };
    if matches!(
        ctx.draft(),
        Draft::Draft201909 | Draft::Draft7 | Draft::Draft6 | Draft::Draft4
    ) {
        if let Some(tuple) = schema.as_array() {
            let limit = if shared::builtin(ctx, "additionalItems")
                && parent.contains_key("additionalItems")
            {
                usize::MAX
            } else {
                tuple.len()
            };
            return (Some(limit), false);
        }
    }
    (None, true)
}

/// Enter the branch resource so nested identifiers and dialects apply to its coverage.
fn compile_branch<'a, F: Json>(
    ctx: &compiler::Context<'_, F>,
    schema: &'a Value,
    graph: &mut Builder<ItemsValidators<F>>,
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
    graph: &mut Builder<ItemsValidators<F>>,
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
    graph: &mut Builder<ItemsValidators<F>>,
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

/// Validator for the `unevaluatedItems` keyword.
pub(crate) struct UnevaluatedItemsValidator<F: Json = SerdeJson> {
    location: Location,
    graph: Graph<ItemsValidators<F>>,
    root: MarkerId,
}

impl UnevaluatedItemsValidator {
    pub(crate) fn compile<'a, F: Json>(
        ctx: &'a compiler::Context<F>,
        parent: &'a Map<String, Value>,
    ) -> CompilationResult<'a, F> {
        let mut graph = Builder::default();
        let root = compile_markers(ctx, parent, &mut graph)?;
        let graph = graph.finish();

        Ok(Box::new(UnevaluatedItemsValidator {
            location: ctx.location().join("unevaluatedItems"),
            graph,
            root,
        }))
    }
}

impl<F: Json> Validate<F> for UnevaluatedItemsValidator<F> {
    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        if let Some(array) = instance.as_array() {
            let mut indexes = vec![false; array.len()];
            ItemsValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut indexes,
                ctx,
                false,
            );

            for (item, is_evaluated) in array.elements().zip(indexes) {
                if !is_evaluated {
                    if let Some(validator) = &self.graph[self.root].unevaluated {
                        if !validator.is_valid(&item, ctx) {
                            return false;
                        }
                    } else {
                        // unevaluatedItems: false and item not evaluated
                        return false;
                    }
                }
            }
        }
        true
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if let Some(array) = instance.as_array() {
            let mut indexes = vec![false; array.len()];
            ItemsValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut indexes,
                ctx,
                false,
            );
            let mut unevaluated = vec![];

            for (item, is_evaluated) in array.elements().zip(indexes) {
                if !is_evaluated {
                    let is_valid = if let Some(validator) = &self.graph[self.root].unevaluated {
                        validator.is_valid(&item, ctx)
                    } else {
                        false
                    };

                    if !is_valid {
                        unevaluated.push(item.to_value().to_string());
                    }
                }
            }

            if !unevaluated.is_empty() {
                return Err(ValidationError::unevaluated_items(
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

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        if let Some(array) = instance.as_array() {
            let mut indexes = vec![false; array.len()];
            ItemsValidators::mark(
                &self.graph,
                self.root,
                &mut Active::new(),
                instance,
                &mut indexes,
                ctx,
                false,
            );
            let mut children = ChildList::default();
            let mut unevaluated = Vec::new();
            let mut invalid = false;
            let mut applied = false;

            for (idx, (item, is_evaluated)) in array.elements().zip(indexes.iter()).enumerate() {
                if *is_evaluated {
                    continue;
                }
                applied = true;
                if let Some(validator) = &self.graph[self.root].unevaluated {
                    let child =
                        validator.evaluate_instance_below(&item, &location.push(idx), tracker, ctx);
                    if !child.valid {
                        invalid = true;
                        unevaluated.push(item.to_value().to_string());
                    }
                    children.push(&mut ctx.arena, child);
                } else {
                    invalid = true;
                    unevaluated.push(item.to_value().to_string());
                }
            }

            let mut errors = Vec::new();
            if !unevaluated.is_empty() {
                errors.push(ErrorDescription::from_validation_error(
                    &ValidationError::unevaluated_items(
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
                    annotations: applied.then(|| Annotations::new(Value::Bool(true))),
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
    Some(UnevaluatedItemsValidator::compile(ctx, parent))
}

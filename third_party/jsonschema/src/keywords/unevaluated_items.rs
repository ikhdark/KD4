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
        contains: if siblings {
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

#[cfg(test)]
mod tests {
    fn audit_graph(schema: &Value) -> (super::Graph<super::ItemsValidators>, super::MarkerId) {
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
        definitions.insert("d0".to_owned(), json!({"prefixItems":[true]}));
        for i in 1..=DEPTH {
            let reference = format!("#/$defs/d{}", i - 1);
            definitions.insert(
                format!("d{i}"),
                json!({"allOf":[{"$ref":reference},{"$ref":reference}]}),
            );
        }
        let schema = json!({"$defs":definitions,"$ref":format!("#/$defs/d{DEPTH}"),"unevaluatedItems":false});
        let (graph, _) = audit_graph(&schema);
        // Root + DEPTH+1 distinct targets + two branch positions per level.
        assert_eq!(graph.len(), 3 * DEPTH + 2);
        assert!(crate::validator_for(&schema).unwrap().is_valid(&json!([1])));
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
                    "$schema": draft, "$defs": {"t": {"items":true}},
                    (foreign): pointer, "unevaluatedItems": false
                });
                let validator = crate::validator_for(&schema).expect("inactive ref is ignored");
                assert!(!validator.is_valid(&json!([1])), "{draft}: {pointer}");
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
        let target =
            json!({"$id": target_uri, "$schema": meta_uri, "unevaluatedItems":{"type":"integer"}});
        let registry = crate::Registry::new()
            .add(meta_uri, &meta)
            .unwrap()
            .add(target_uri, &target)
            .unwrap()
            .prepare()
            .unwrap();
        let root = json!({"$ref":target_uri, "unevaluatedItems":false});
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        assert!(!validator.is_valid(&json!([1])));
    }

    #[test]
    fn audit_legacy_ref_siblings_do_not_evaluate() {
        let uri = "https://example.test/legacy";
        let target = json!({
            "$schema":"http://json-schema.org/draft-07/schema#",
            "definitions":{"target":{}}, "$ref":"#/definitions/target", "items":[true],
            "if": {}, "then": {"items":[true]}
        });
        let registry = crate::Registry::new()
            .add(uri, &target)
            .unwrap()
            .prepare()
            .unwrap();
        let root = json!({"$ref":uri, "unevaluatedItems":false});
        let validator = crate::options()
            .with_registry(&registry)
            .build(&root)
            .unwrap();
        let instance = json!([1]);
        assert!(!validator.is_valid(&instance));
        assert_eq!(validator.iter_errors(&instance).count(), 1);
    }

    #[test]
    fn audit_boolean_one_of_counts_all_matches() {
        for (branch, expected) in [(true, false), (false, true)] {
            let schema =
                json!({"oneOf":[branch, {"prefixItems":[true]}], "unevaluatedItems":false});
            let validator = crate::validator_for(&schema).unwrap();
            let instance = json!([1]);
            assert_eq!(validator.is_valid(&instance), expected);
            assert_eq!(
                validator
                    .iter_errors(&instance)
                    .any(|e| e.schema_path().as_str() == "/unevaluatedItems"),
                !expected
            );
            assert_eq!(
                validator
                    .evaluate(&instance)
                    .iter_errors()
                    .any(|e| e.schema_location == "/unevaluatedItems"),
                !expected
            );
        }
    }

    #[test]
    fn audit_successful_keyword_annotation_reaches_all_outputs() {
        let instance = json!([1, 2]);
        let expected = json!(true);
        fn contains(unit: &Value, expected: &Value) -> bool {
            (unit["evaluationPath"] == "/unevaluatedItems" && &unit["annotations"] == expected)
                || unit["details"]
                    .as_array()
                    .is_some_and(|children| children.iter().any(|child| contains(child, expected)))
        }
        for schema in [json!(true), json!({"type":"integer"})] {
            let schema = json!({"prefixItems":[true], "unevaluatedItems":schema});
            let validator = crate::validator_for(&schema).unwrap();
            let result = validator.evaluate(&instance);
            assert!(result.flag().valid);
            assert_eq!(
                result
                    .iter_annotations()
                    .find(|a| a.schema_location == "/unevaluatedItems")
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
        let schema =
            json!({"anyOf":[{"prefixItems":[true]}, false], "unevaluatedItems":{"probe":true}});
        let validator = crate::options()
            .with_keyword("probe", move |_, _, _| {
                Ok(Box::new(CoverageProbe(Arc::clone(&counter))))
            })
            .build(&schema)
            .unwrap();
        let rejected = json!(["covered", "first", "second"]);
        assert!(!validator.is_valid(&rejected));
        assert_eq!(calls.swap(0, Ordering::Relaxed), 1);
        assert!(validator.validate(&rejected).is_err());
        assert_eq!(calls.swap(0, Ordering::Relaxed), 2);
        assert!(validator.is_valid(&json!(["covered", 2])));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn audit_shared_target_keeps_each_scope() {
        let a = "https://example.test/a";
        let b = "https://example.test/b";
        let common = "https://example.test/common";
        let fallback = "https://example.test/fallback";
        let root = json!({"allOf":[{"$ref":a},{"$ref":b}], "unevaluatedItems":false});
        let scope = |covers: Value| {
            json!({
                "$defs":{"choice":{"$dynamicAnchor":"slot","prefixItems":covers}},
                "$ref":common
            })
        };
        let schema_a = scope(json!([true]));
        let schema_b = scope(json!([true, true]));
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
        let covered = json!([1, 2]);
        assert!(validator.is_valid(&covered));
        assert!(validator.validate(&covered).is_ok());
        assert!(validator.evaluate(&covered).flag().valid);
        assert!(!validator.is_valid(&json!([1, 2, 3])));
    }

    #[test]
    fn audit_draft_2019_contains_marks_matches() {
        let schema = json!({
            "$schema":"https://json-schema.org/draft/2019-09/schema",
            "items":[{"type":"string"}, {"type":"string"}],
            "contains":{"minLength":3}, "unevaluatedItems":false
        });
        let validator = crate::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&json!(["a", "b", "ccc"])));
        assert!(!validator.is_valid(&json!(["a", "b", "ccc", "d"])));
    }

    use referencing::Draft;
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

    // The reference beside the keyword evaluates the items of the node it points to
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2019-09/schema", "$defs": {"R": {"items": [{"type": "integer"}, {"$recursiveRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2]]), &[]; "2019-09 prefixed item")]
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2019-09/schema", "$defs": {"R": {"items": [{"type": "integer"}, {"$recursiveRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2, [3]]]), &[]; "2019-09 nested prefixed item")]
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2019-09/schema", "$defs": {"R": {"items": [{"type": "integer"}, {"$recursiveRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2, 3, 4]]), &[("/1", "/$ref/items/1/unevaluatedItems", "Unevaluated items are not allowed ('4' was unexpected)")]; "2019-09 item past the prefix")]
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2019-09/schema", "$defs": {"R": {"items": [{"type": "integer"}, {"$recursiveRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2, [3, 4, 5]]]), &[("/1/1", "/$ref/items/1/$recursiveRef/$ref/items/1/unevaluatedItems", "Unevaluated items are not allowed ('5' was unexpected)")]; "2019-09 nested item past the prefix")]
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": {"R": {"prefixItems": [{"type": "integer"}, {"$dynamicRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2]]), &[]; "2020-12 prefixed item")]
    #[test_case(&json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "$defs": {"R": {"prefixItems": [{"type": "integer"}, {"$dynamicRef": "#", "unevaluatedItems": false}]}}, "$ref": "#/$defs/R"}), &json!([1, [2, 3, 4]]), &[("/1", "/$ref/prefixItems/1/unevaluatedItems", "Unevaluated items are not allowed ('4' was unexpected)")]; "2020-12 item past the prefix")]
    fn reference_to_root_evaluates_the_root_items(
        schema: &Value,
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
        assert_eq!(errors(schema, instance), expected);
    }

    #[test_case(Draft::Draft201909, &json!([]), true; "2019-09 empty array")]
    #[test_case(Draft::Draft201909, &json!([1]), false; "2019-09 leaves the first item unevaluated")]
    #[test_case(Draft::Draft202012, &json!([1]), true; "2020-12 evaluates the prefixed index")]
    #[test_case(Draft::Draft202012, &json!([1, 2]), false; "2020-12 leaves the index past the prefix unevaluated")]
    fn prefix_items_evaluate_only_where_the_draft_defines_them(
        draft: Draft,
        instance: &Value,
        expected: bool,
    ) {
        let validator = crate::options()
            .with_draft(draft)
            .build(&json!({"prefixItems": [{"type": "integer"}], "unevaluatedItems": false}))
            .expect("schema compiles");
        assert_eq!(validator.is_valid(instance), expected);
    }

    #[test]
    fn dynamic_ref_cycle_does_not_overflow() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root",
            "$dynamicAnchor": "node",
            "type": "array",
            "$dynamicRef": "#node",
            "unevaluatedItems": false
        });

        let validator = crate::options().build(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!([])));
    }

    // A `$ref` cycle back to the node evaluates exactly what the node evaluates
    #[test_case(&json!({"$ref": "#"}); "self reference")]
    #[test_case(&json!({"$id": "https://example.com/root.json", "$ref": "https://example.com/root.json"}); "self through id")]
    #[test_case(&json!({"allOf": [{"$ref": "#"}]}); "self through allOf")]
    #[test_case(&json!({"if": {"$ref": "#"}}); "self through if")]
    #[test_case(&json!({"$defs": {"a": {"$ref": "#/$defs/b"}, "b": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"}); "mutually recursive definitions")]
    #[test_case(&json!({"$defs": {"a": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"}); "self recursive definition")]
    fn ref_cycle_evaluates_what_the_node_evaluates(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "prefixItems": [true],
            "unevaluatedItems": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!([1])));
        assert!(!validator.is_valid(&json!([1, 2])));
    }

    // The keyword inside a recursive definition sees the definition's own prefix
    #[test]
    fn ref_cycle_inside_definition_evaluates_the_definition() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "node": {
                    "prefixItems": [{"$ref": "#/$defs/node"}],
                    "allOf": [{"$ref": "#/$defs/node"}],
                    "unevaluatedItems": false
                }
            },
            "$ref": "#/$defs/node"
        });

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!([[[]]])));
        assert!(!validator.is_valid(&json!([[[], 1]])));
    }

    #[test]
    fn prefix_items_do_not_evaluate_without_applicator_vocabulary() {
        let meta = json!({
            "$id": "json-schema:///meta/no-applicator-items",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$vocabulary": {
                "https://json-schema.org/draft/2020-12/vocab/core": true,
                "https://json-schema.org/draft/2020-12/vocab/validation": true,
                "https://json-schema.org/draft/2020-12/vocab/unevaluated": true,
                "https://json-schema.org/draft/2020-12/vocab/format-annotation": true
            }
        });
        let registry = crate::Registry::new()
            .add("json-schema:///meta/no-applicator-items", &meta)
            .expect("resource accepted")
            .prepare()
            .expect("registry build failed");
        let schema = json!({
            "$schema": "json-schema:///meta/no-applicator-items",
            "prefixItems": [{"type": "integer"}],
            "unevaluatedItems": false
        });
        let validator = crate::options()
            .with_registry(&registry)
            .build(&schema)
            .expect("schema compiles");
        assert!(validator.is_valid(&json!([])));
        assert!(!validator.is_valid(&json!([1])));
    }

    #[test]
    fn dynamic_ref_cycle_via_all_of_does_not_overflow() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root",
            "$dynamicAnchor": "node",
            "type": "array",
            "allOf": [{ "$dynamicRef": "#node" }],
            "unevaluatedItems": false
        });

        let validator = crate::options().build(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!([])));
    }

    #[test]
    fn test_unevaluated_items_with_recursion() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "allOf": [
                {
                    "$ref": "#/$defs/array_1"
                }
            ],
            "unevaluatedItems": false,
            "$defs": {
                "array_1": {
                    "type": "array",
                    "prefixItems": [
                        {
                            "type": "string"
                        },
                        {
                            "allOf": [
                                {
                                    "$ref": "#/$defs/array_2"
                                }
                            ],
                            "type": "array",
                            "unevaluatedItems": false
                        }
                    ]
                },
                "array_2": {
                    "type": "array",
                    "prefixItems": [
                        {
                            "type": "number"
                        },
                        {
                            "allOf": [
                                {
                                    "$ref": "#/$defs/array_1"
                                }
                            ],
                            "type": "array",
                            "unevaluatedItems": false
                        }
                    ]
                }
            }
        });

        let validator = crate::validator_for(&schema).expect("Schema should compile");

        // This instance should fail validation because the nested array has an unevaluated item
        let instance = json!([
            "string",
            [
                42,
                [
                    "string",
                    [
                        42,
                        "unexpected" // This item should cause validation to fail
                    ]
                ]
            ]
        ]);

        assert!(!validator.is_valid(&instance));
        assert!(validator.validate(&instance).is_err());

        // This instance should pass validation as all items are evaluated
        let valid_instance = json!(["string", [42, ["string", [42]]]]);

        assert!(validator.is_valid(&valid_instance));
        assert!(validator.validate(&valid_instance).is_ok());
    }

    #[test_case(&json!({"allOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "allOf")]
    #[test_case(&json!({"anyOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "anyOf")]
    #[test_case(&json!({"oneOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "oneOf")]
    #[test_case(&json!({"if": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "if branch")]
    #[test_case(&json!({"if": {}, "then": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "then branch")]
    #[test_case(&json!({"if": {"not": {}}, "else": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "else branch")]
    fn subresource_id_resolves_relative_reference_against_its_own_base(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.json",
            "$defs": {
                "reachable_through_the_branch_id": {
                    "$id": "https://example.com/nested/target.json",
                    "prefixItems": [{"type": "string"}]
                },
                "reachable_through_the_root_id": {
                    "$id": "https://example.com/target.json",
                    "prefixItems": [{"type": "string"}, {"type": "string"}]
                }
            },
            "unevaluatedItems": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!(["x"])));
        assert!(!validator.is_valid(&json!(["x", "y"])));
    }

    #[test_case(&json!({"allOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "allOf")]
    #[test_case(&json!({"anyOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "anyOf")]
    #[test_case(&json!({"oneOf": [{"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}]}); "oneOf")]
    #[test_case(&json!({"if": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "if branch")]
    #[test_case(&json!({"if": {}, "then": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "then branch")]
    #[test_case(&json!({"if": {"not": {}}, "else": {"$id": "https://example.com/nested/branch.json", "$ref": "target.json"}}); "else branch")]
    fn subresource_id_keeps_the_schema_compilable(applicator: &Value) {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.json",
            "$defs": {
                "target": {
                    "$id": "https://example.com/nested/target.json",
                    "prefixItems": [{"type": "string"}]
                }
            },
            "unevaluatedItems": false
        });
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());

        crate::validator_for(&schema).expect("schema compiles");
    }

    #[test]
    fn reference_target_resolves_its_own_relative_reference() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/root.json",
            "$defs": {
                "outer": {
                    "$id": "https://example.com/nested/outer.json",
                    "$ref": "inner.json"
                },
                "reachable_through_the_outer_id": {
                    "$id": "https://example.com/nested/inner.json",
                    "prefixItems": [{"type": "string"}]
                },
                "reachable_through_the_root_id": {
                    "$id": "https://example.com/inner.json",
                    "prefixItems": [{"type": "string"}, {"type": "string"}]
                }
            },
            "$ref": "https://example.com/nested/outer.json",
            "unevaluatedItems": false
        });

        let validator = crate::validator_for(&schema).expect("schema compiles");

        assert!(validator.is_valid(&json!(["x"])));
        assert!(!validator.is_valid(&json!(["x", "y"])));
    }

    const FIRST_UNEXPECTED: &[(&str, &str)] = &[(
        "/unevaluatedItems",
        "Unevaluated items are not allowed ('1' was unexpected)",
    )];

    // Boolean and empty subschemas evaluate nothing; the branches they select still do
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": true, "then": {"items": [{}]}}), &[]; "2019-09 if true with then")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": false, "else": {"items": [{}]}}), &[]; "2019-09 if false with else")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": true, "else": {"items": [{}]}}), FIRST_UNEXPECTED; "2019-09 if true with else only")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": false, "then": {"items": [{}]}}), FIRST_UNEXPECTED; "2019-09 if false with then only")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": true, "then": true}), FIRST_UNEXPECTED; "2019-09 if true with then true")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": true, "then": {"items": true}}), &[]; "2019-09 if true with then items true")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": {}, "then": {"items": [{}]}}), &[]; "2019-09 if empty with then")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"if": true, "then": {"if": false, "else": {"items": [{}]}}}), &[]; "2019-09 nested boolean if")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"allOf": [true]}), FIRST_UNEXPECTED; "2019-09 allOf true")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"allOf": [true, {"items": [{}]}]}), &[]; "2019-09 allOf true and object")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"anyOf": [true, {"items": [{}]}]}), &[]; "2019-09 anyOf true and object")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"oneOf": [false, {"items": [{}]}]}), &[]; "2019-09 oneOf false and object")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"not": false}), FIRST_UNEXPECTED; "2019-09 not false")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"$defs": {"t": true}, "$ref": "#/$defs/t"}), FIRST_UNEXPECTED; "2019-09 ref to true")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"items": true}), &[]; "2019-09 items true")]
    #[test_case("https://json-schema.org/draft/2019-09/schema", &json!({"items": [true]}), &[]; "2019-09 items true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": true, "then": {"prefixItems": [{}]}}), &[]; "2020-12 if true with then")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": false, "else": {"prefixItems": [{}]}}), &[]; "2020-12 if false with else")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": true, "else": {"prefixItems": [{}]}}), FIRST_UNEXPECTED; "2020-12 if true with else only")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": false, "then": {"prefixItems": [{}]}}), FIRST_UNEXPECTED; "2020-12 if false with then only")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": true, "then": true}), FIRST_UNEXPECTED; "2020-12 if true with then true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": true, "then": {"items": true}}), &[]; "2020-12 if true with then items true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": {}, "then": {"prefixItems": [{}]}}), &[]; "2020-12 if empty with then")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"if": true, "then": {"if": false, "else": {"prefixItems": [{}]}}}), &[]; "2020-12 nested boolean if")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"allOf": [true]}), FIRST_UNEXPECTED; "2020-12 allOf true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"allOf": [true, {"prefixItems": [{}]}]}), &[]; "2020-12 allOf true and object")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"anyOf": [true, {"prefixItems": [{}]}]}), &[]; "2020-12 anyOf true and object")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"oneOf": [false, {"prefixItems": [{}]}]}), &[]; "2020-12 oneOf false and object")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"not": false}), FIRST_UNEXPECTED; "2020-12 not false")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"$defs": {"t": true}, "$ref": "#/$defs/t"}), FIRST_UNEXPECTED; "2020-12 ref to true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"items": true}), &[]; "2020-12 items true")]
    #[test_case("https://json-schema.org/draft/2020-12/schema", &json!({"prefixItems": [true]}), &[]; "2020-12 prefixItems true")]
    fn boolean_subschemas(draft: &str, applicator: &Value, expected: &[(&str, &str)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(location, message)| ((*location).to_owned(), (*message).to_owned()))
            .collect();
        // `evaluate()` also lists the `false` subschema rejecting the unevaluated value
        let mut evaluation_expected = expected.clone();
        if !expected.is_empty() {
            evaluation_expected.push((
                "/unevaluatedItems".to_owned(),
                "False schema does not allow 1".to_owned(),
            ));
        }
        let mut schema = json!({"$schema": draft, "unevaluatedItems": false});
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(applicator.as_object().expect("object applicator").clone());
        assert_eq!(
            errors_and_evaluation(&schema, &json!([1])),
            (
                expected.is_empty(),
                expected.clone(),
                expected.is_empty(),
                evaluation_expected
            )
        );
    }

    #[test]
    fn malformed() {
        crate::tests_util::assert_compile_error(
            &json!({"unevaluatedItems": 5}),
            "5 is not of types \"boolean\", \"object\"",
            "/unevaluatedItems",
        );
    }

    // A cycle back to the root through a nested resource validates as it does without that resource
    #[test_case("$ref", &json!([]), true; "ref empty")]
    #[test_case("$ref", &json!([1]), true; "ref integer item")]
    #[test_case("$ref", &json!(["a"]), false; "ref string item")]
    #[test_case("$dynamicRef", &json!([]), true; "dynamic ref empty")]
    #[test_case("$dynamicRef", &json!([1]), true; "dynamic ref integer item")]
    #[test_case("$dynamicRef", &json!(["a"]), false; "dynamic ref string item")]
    fn ref_cycle_across_resources(reference: &str, instance: &Value, expected: bool) {
        let schema = |branch_id: Option<&str>| {
            let mut branch = json!({reference: "https://a.com", "unevaluatedItems": false});
            if let Some(id) = branch_id {
                branch["$id"] = json!(id);
            }
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "$id": "https://a.com",
                "anyOf": [branch],
                "unevaluatedItems": {"type": "integer"}
            })
        };
        let without_resource = crate::validator_for(&schema(None)).expect("schema compiles");

        let validator =
            crate::validator_for(&schema(Some("https://b.com"))).expect("schema compiles");

        assert_eq!(validator.is_valid(instance), expected);
        assert_eq!(validator.validate(instance).is_ok(), expected);
        assert_eq!(without_resource.is_valid(instance), expected);
    }

    // Each subschema carries its own `unevaluatedItems` and refers back to the root, which
    // reaches the subschema again through a keyword that is not an allOf/anyOf/oneOf branch.
    #[test_case(&json!({"unevaluatedItems": {"$ref": "#", "unevaluatedItems": {}}}); "the keyword itself")]
    #[test_case(&json!({"contains": {"$ref": "#", "unevaluatedItems": {}}}); "contains")]
    #[test_case(&json!({"if": {"$ref": "#", "unevaluatedItems": {}}}); "if")]
    fn coverage_subschema_that_refers_to_an_ancestor_compiles(schema: &Value) {
        let validator = crate::validator_for(schema).expect("schema compiles");
        for instance in [json!([1]), json!([[1]]), json!([[], [1]]), json!(1)] {
            assert!(validator.is_valid(&instance), "{instance}");
            assert_eq!(validator.iter_errors(&instance).count(), 0, "{instance}");
        }
    }
}

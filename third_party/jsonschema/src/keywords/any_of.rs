use crate::LazyInstance;
use std::borrow::Cow;

use crate::{
    compiler,
    error::ValidationError,
    evaluation::ChildList,
    keywords::discriminator::{Candidates, Discriminator, Dispatch, NoDispatch},
    node::SchemaNode,
    paths::{LazyLocation, Location, RefTracker},
    types::JsonType,
    validator::{EvaluationResult, Validate, ValidationContext},
    Json, Node, SerdeJson,
};
use serde_json::{Map, Value};

use super::CompilationResult;

pub(crate) struct AnyOfValidator<F: Json, D = NoDispatch> {
    schemas: Vec<SchemaNode<F>>,
    dispatch: D,
    location: Location,
}

impl AnyOfValidator<SerdeJson> {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(
        ctx: &compiler::Context<F>,
        schema: &'a Value,
    ) -> CompilationResult<'a, F> {
        if let Value::Array(items) = schema {
            let ctx = ctx.new_at_location("anyOf");
            let mut schemas = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let ctx = ctx.new_at_location(idx);
                let node = compiler::compile(&ctx, ctx.as_resource_ref(item))?;
                schemas.push(node);
            }
            let location = ctx.location().clone();
            Ok(match Discriminator::compile(&ctx, items) {
                Some(dispatch) => Box::new(AnyOfValidator {
                    schemas,
                    dispatch,
                    location,
                }),
                None => Box::new(AnyOfValidator {
                    schemas,
                    dispatch: NoDispatch,
                    location,
                }),
            })
        } else {
            let location = ctx.location().join("anyOf");
            Err(ValidationError::single_type_error(
                location.clone(),
                location,
                Location::new(),
                LazyInstance::Ready(Cow::Borrowed(schema)),
                JsonType::Array,
            ))
        }
    }
}

impl<F: Json, D: Dispatch<F>> AnyOfValidator<F, D> {
    fn validate_branches<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        let check_errors_for_validity = match self.dispatch.candidates(instance) {
            Candidates::All => true,
            Candidates::One(idx) if self.schemas[idx].is_valid(instance, ctx) => return Ok(()),
            _ => false,
        };
        // Without dispatch, the branch's errors determine its validity in the same pass.
        // Prechecking the entire union here would repeat this work at every nested anyOf.
        let mut branches = Vec::new();
        for schema in &self.schemas {
            let mut branch = Vec::new();
            schema.collect_errors(instance, location, tracker, ctx, &mut branch);
            if check_errors_for_validity && branch.is_empty() {
                return Ok(());
            }
            branches.push(branch);
        }
        Err(ValidationError::any_of(
            self.location.clone(),
            crate::paths::capture_evaluation_path(tracker, &self.location),
            location.into(),
            instance.lazy_value(),
            branches,
        ))
    }
}

impl<F: Json, D: Dispatch<F>> Validate<F> for AnyOfValidator<F, D> {
    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        match self.dispatch.candidates(instance) {
            Candidates::All => self.schemas.iter().any(|s| s.is_valid(instance, ctx)),
            Candidates::One(idx) => self.schemas[idx].is_valid(instance, ctx),
            Candidates::None => false,
        }
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        self.validate_branches(instance, location, tracker, ctx)
    }

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        self.evaluate_with_location(instance, location, &location.into(), tracker, ctx)
    }

    fn evaluate_with_location(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        instance_location: &Location,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        let mut failed_candidate = None;
        match self.dispatch.candidates(instance) {
            Candidates::One(idx) => {
                let child = self.schemas[idx].evaluate_instance_at(
                    instance,
                    location,
                    instance_location,
                    tracker,
                    ctx,
                );
                if child.valid {
                    return EvaluationResult::from_node(&mut ctx.arena, child);
                }
                failed_candidate = Some((idx, child));
            }
            Candidates::None => {}
            Candidates::All => {
                // All successful branches contribute annotations (spec §10.2.1.2).
                // The cheap check avoids building output for branches we may discard.
                let valid: Vec<_> = self
                    .schemas
                    .iter()
                    .filter(|node| node.is_valid(instance, ctx))
                    .collect();
                if !valid.is_empty() {
                    let mut children = ChildList::default();
                    for node in valid {
                        let child = node.evaluate_instance_at(
                            instance,
                            location,
                            instance_location,
                            tracker,
                            ctx,
                        );
                        children.push(&mut ctx.arena, child);
                    }
                    return EvaluationResult::from_children(children);
                }
            }
        }

        // No valid branch: retain every failure in schema order, including the one already run.
        let mut failures = ChildList::default();
        for (idx, node) in self.schemas.iter().enumerate() {
            let child = match failed_candidate.take() {
                Some((seen, child)) if idx == seen => child,
                pending => {
                    failed_candidate = pending;
                    node.evaluate_instance_at(instance, location, instance_location, tracker, ctx)
                }
            };
            failures.push(&mut ctx.arena, child);
        }
        EvaluationResult::from_children(failures)
    }
}

/// Optimized validator for `anyOf` with a single subschema.
pub(crate) struct SingleAnyOfValidator<F: Json> {
    node: SchemaNode<F>,
    location: Location,
}

impl SingleAnyOfValidator<SerdeJson> {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(
        ctx: &compiler::Context<F>,
        schema: &'a Value,
    ) -> CompilationResult<'a, F> {
        let any_of_ctx = ctx.new_at_location("anyOf");
        let item_ctx = any_of_ctx.new_at_location(0);
        let node = compiler::compile(&item_ctx, item_ctx.as_resource_ref(schema))?;
        Ok(Box::new(SingleAnyOfValidator {
            node,
            location: any_of_ctx.location().clone(),
        }))
    }
}

impl<F: Json> Validate<F> for SingleAnyOfValidator<F> {
    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        self.node.is_valid(instance, ctx)
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        let mut branch = Vec::new();
        self.node
            .collect_errors(instance, location, tracker, ctx, &mut branch);
        if branch.is_empty() {
            Ok(())
        } else {
            Err(ValidationError::any_of(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
                vec![branch],
            ))
        }
    }

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        self.evaluate_with_location(instance, location, &location.into(), tracker, ctx)
    }

    fn evaluate_with_location(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        instance_location: &Location,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        let node =
            self.node
                .evaluate_instance_at(instance, location, instance_location, tracker, ctx);
        EvaluationResult::from_node(&mut ctx.arena, node)
    }
}

#[inline]
pub(crate) fn compile<'a, F: Json>(
    ctx: &compiler::Context<F>,
    _: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    if let Value::Array(items) = schema {
        match items.as_slice() {
            [item] => Some(SingleAnyOfValidator::compile(ctx, item)),
            _ => Some(AnyOfValidator::compile(ctx, schema)),
        }
    } else {
        let location = ctx.location().join("anyOf");
        Some(Err(ValidationError::single_type_error(
            location.clone(),
            location,
            Location::new(),
            LazyInstance::Ready(Cow::Borrowed(schema)),
            JsonType::Array,
        )))
    }
}

#[cfg(test)]
mod tests {
    use crate::tests_util;
    use serde_json::{json, Value};
    use test_case::test_case;

    #[test_case(&json!({"anyOf": [{"type": "string"}]}), &json!(1), "/anyOf")]
    #[test_case(&json!({"anyOf": [{"type": "integer"}, {"type": "string"}]}), &json!({}), "/anyOf")]
    fn location(schema: &Value, instance: &Value, expected: &str) {
        tests_util::assert_schema_location(schema, instance, expected);
    }

    #[test]
    fn malformed() {
        tests_util::assert_compile_error(
            &json!({"anyOf": 5}),
            "5 is not of type \"array\"",
            "/anyOf",
        );
    }

    #[test_case(false; "multi branch")]
    #[test_case(true; "single branch")]
    fn failed_nested_any_of_visits_leaves_once_per_diagnostic_traversal(single: bool) {
        use crate::{error::ValidationErrorKind, Keyword, ValidationError};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        struct Probe(Arc<AtomicUsize>);
        impl<'i> Keyword<'i> for Probe {
            fn validate(&self, _: &'i Value) -> Result<(), ValidationError<'i>> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ValidationError::custom("expected rejection"))
            }

            fn is_valid(&self, _: &'i Value) -> bool {
                self.0.fetch_add(1, Ordering::Relaxed);
                false
            }
        }

        let leaf = json!({"probe": true});
        let mut schema = leaf.clone();
        for _ in 0..3 {
            schema = if single {
                json!({"anyOf": [schema]})
            } else {
                json!({"anyOf": [schema, leaf]})
            };
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let validator = crate::draft202012::options()
            .with_keyword("probe", move |_: &serde_json::Map<String, Value>, _, _| {
                Ok(Box::new(Probe(Arc::clone(&counter))) as Box<dyn for<'i> Keyword<'i>>)
            })
            .build(&schema)
            .expect("schema builds");
        let instance = json!(0);
        let error = validator.validate(&instance).expect_err("union fails");
        let ValidationErrorKind::AnyOf { context } = error.kind() else {
            panic!("expected anyOf errors")
        };
        assert_eq!(context.len(), if single { 1 } else { 2 });
        assert_eq!(calls.swap(0, Ordering::Relaxed), if single { 1 } else { 4 });
        assert_eq!(validator.iter_errors(&instance).count(), 1);
        assert_eq!(calls.load(Ordering::Relaxed), if single { 1 } else { 4 });
    }

    #[test]
    fn evaluation_without_a_unique_candidate_keeps_all_successful_annotations() {
        let validator = crate::draft202012::new(&json!({
            "anyOf": [
                {"title": "first"},
                {"title": "second"},
                {"type": "integer", "title": "not selected"}
            ]
        }))
        .expect("schema builds");
        let instance = json!("value");
        let evaluation = validator.evaluate(&instance);
        assert!(evaluation.is_valid());
        let annotations: Vec<_> = evaluation
            .iter_annotations()
            .map(|entry| (entry.schema_location, entry.annotations.value().clone()))
            .collect();
        assert_eq!(
            annotations,
            [
                ("/anyOf/0", json!({"title": "first"})),
                ("/anyOf/1", json!({"title": "second"}))
            ]
        );
    }
}

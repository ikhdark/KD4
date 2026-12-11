use crate::{
    compiler,
    error::ValidationError,
    evaluation::ChildList,
    keywords::CompilationResult,
    node::SchemaNode,
    paths::{LazyLocation, Location, RefTracker},
    validator::{EvaluationResult, Validate, ValidationContext},
    Json, Node, Object,
};
use serde_json::{Map, Value};

pub(crate) struct PropertyNamesObjectValidator<F: Json> {
    node: SchemaNode<F>,
}

impl<F: Json> PropertyNamesObjectValidator<F> {
    #[inline]
    pub(crate) fn compile<'a>(
        ctx: &compiler::Context<F>,
        schema: &'a Value,
    ) -> CompilationResult<'a, F> {
        let ctx = ctx.new_at_location("propertyNames");
        Ok(Box::new(PropertyNamesObjectValidator {
            node: compiler::compile(&ctx, ctx.as_resource_ref(schema))?,
        }))
    }
}

impl<F: Json> Validate<F> for PropertyNamesObjectValidator<F> {
    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        if let Some(object) = instance.as_object() {
            let mut buffer = F::StringBuffer::default();
            for (name, _) in object.members() {
                let valid = F::with_string_node(&mut buffer, name.as_ref(), |node| {
                    self.node.is_valid(&node, ctx)
                });
                if !valid {
                    return false;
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
        if let Some(object) = instance.as_object() {
            let mut buffer = F::StringBuffer::default();
            for (name, _) in object.members() {
                let result = F::with_string_node(&mut buffer, name.as_ref(), |node| {
                    self.node
                        .validate(&node, location, tracker, ctx)
                        .map_err(ValidationError::to_owned)
                });
                if let Err(error) = result {
                    return Err(ValidationError::property_names(
                        location.into(),
                        instance.lazy_value(),
                        error,
                    ));
                }
            }
        }
        Ok(())
    }

    fn collect_errors<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
        errors: &mut Vec<ValidationError<'i>>,
    ) {
        let Some(object) = instance.as_object() else {
            return;
        };
        let mut buffer = F::StringBuffer::default();
        let mut name_errors = Vec::new();
        for (name, _) in object.members() {
            // Each name collects into its own list, so only this check sees `errors` fill up.
            if ctx.collection_stopped(errors) {
                return;
            }
            F::with_string_node(&mut buffer, name.as_ref(), |node| {
                let mut collected = Vec::new();
                self.node
                    .collect_errors(&node, location, tracker, ctx, &mut collected);
                name_errors.extend(collected.into_iter().map(ValidationError::to_owned));
            });
            for error in name_errors.drain(..) {
                errors.push(ValidationError::property_names(
                    location.into(),
                    instance.lazy_value(),
                    error,
                ));
            }
        }
    }

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        if let Some(object) = instance.as_object() {
            let mut children = ChildList::default();
            let mut buffer = F::StringBuffer::default();
            for (name, _) in object.members() {
                let child = F::with_string_node(&mut buffer, name.as_ref(), |node| {
                    self.node.evaluate_instance(&node, location, tracker, ctx)
                });
                children.push(&mut ctx.arena, child);
            }
            EvaluationResult::from_children(children)
        } else {
            EvaluationResult::valid_empty()
        }
    }
}

pub(crate) struct PropertyNamesBooleanValidator {
    location: Location,
}

impl PropertyNamesBooleanValidator {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(ctx: &compiler::Context<F>) -> CompilationResult<'a, F> {
        let location = ctx.location().join("propertyNames");
        Ok(Box::new(PropertyNamesBooleanValidator { location }))
    }
}

impl<F: Json> Validate<F> for PropertyNamesBooleanValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        if let Some(object) = instance.as_object() {
            if !object.is_empty() {
                return false;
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
        if <Self as Validate<F>>::is_valid(self, instance, ctx) {
            Ok(())
        } else {
            Err(ValidationError::false_schema(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
            ))
        }
    }
}

#[inline]
pub(crate) fn compile<'a, F: Json>(
    ctx: &compiler::Context<F>,
    _: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    match schema {
        Value::Object(_) => Some(PropertyNamesObjectValidator::compile(ctx, schema)),
        Value::Bool(false) => Some(PropertyNamesBooleanValidator::compile(ctx)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::tests_util;
    use serde_json::{json, Value};
    use test_case::test_case;

    #[test]
    fn schema_audit_property_names_preserves_reference_paths() {
        let root = "https://example.com/root";
        let external = "https://example.com/name";
        let target = json!({"$id": external, "pattern": "^[a-z]+$"});
        let registry = crate::Registry::new()
            .add(external, target)
            .unwrap()
            .prepare()
            .unwrap();
        for (schema, canonical, evaluation_path, absolute) in [
            (
                json!({"$id": root, "$defs": {"Name": {"pattern": "^[a-z]+$"}},
                       "propertyNames": {"$ref": "#/$defs/Name"}}),
                "/$defs/Name/pattern",
                "/propertyNames/$ref/pattern",
                "https://example.com/root#/$defs/Name/pattern",
            ),
            (
                json!({"$id": root, "propertyNames": {"$ref": external}}),
                "/pattern",
                "/propertyNames/$ref/pattern",
                "https://example.com/name#/pattern",
            ),
            (
                json!({"$id": root, "$defs": {"Object": {"propertyNames": {"$ref": external}}},
                       "$ref": "#/$defs/Object"}),
                "/pattern",
                "/$ref/propertyNames/$ref/pattern",
                "https://example.com/name#/pattern",
            ),
        ] {
            let validator = crate::options()
                .with_registry(&registry)
                .build(&schema)
                .unwrap();
            let instance = json!({"1": null});
            assert!(validator.is_valid(&json!({"valid": null})));
            assert!(!validator.is_valid(&instance));
            for error in std::iter::once(validator.validate(&instance).unwrap_err())
                .chain(validator.iter_errors(&instance))
            {
                assert_eq!(error.schema_path().as_str(), canonical);
                assert_eq!(error.evaluation_path().as_str(), evaluation_path);
                assert_eq!(
                    error.absolute_keyword_location().unwrap().as_str(),
                    absolute
                );
                assert_eq!(error.instance_path().as_str(), "");
            }
            let evaluation = validator.evaluate(&instance);
            let list = serde_json::to_value(evaluation.list()).unwrap();
            assert!(
                list["details"].as_array().unwrap().iter().any(|entry| {
                    entry["evaluationPath"] == evaluation_path && entry["instanceLocation"] == ""
                }),
                "{list}"
            );
        }
    }

    // Each key is validated on its own, not concatenated with the ones before it
    #[test_case(&json!({"propertyNames": {"maxLength": 3}}), &json!({"abc": 1, "de": 1}))]
    #[test_case(&json!({"propertyNames": {"maxLength": 3}}), &json!({"a": 1, "bc": 1, "def": 1}))]
    fn keys_validate_independently(schema: &Value, instance: &Value) {
        tests_util::is_valid(schema, instance);
    }

    #[test_case(&json!({"propertyNames": {"maxLength": 2}}), &json!({"ab": 1, "cde": 1}))]
    #[test_case(&json!({"propertyNames": {"minLength": 2}}), &json!({"ab": 1, "c": 1}))]
    fn invalid_key_is_reported(schema: &Value, instance: &Value) {
        tests_util::is_not_valid(schema, instance);
    }

    #[test_case(&json!({"propertyNames": false}), &json!({"foo": 1}), "/propertyNames")]
    #[test_case(&json!({"propertyNames": {"minLength": 2}}), &json!({"f": 1}), "/propertyNames/minLength")]
    fn location(schema: &Value, instance: &Value, expected: &str) {
        tests_util::assert_schema_location(schema, instance, expected);
    }
}

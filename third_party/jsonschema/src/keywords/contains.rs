use crate::{
    compiler,
    error::{ValidationError, ValidationErrorKind},
    evaluation::{absorbed_error_node, Annotations, ChildList, ErrorDescription},
    keywords::CompilationResult,
    node::SchemaNode,
    paths::{LazyLocation, Location, RefTracker},
    validator::{EvaluationResult, Validate, ValidationContext},
    Array, Draft, Json, Node, SerdeJson,
};
use referencing::{Uri, Vocabulary};
use serde_json::{Map, Value};
use std::sync::Arc;

use super::helpers::map_get_u64;

/// The keyword a count failure is reported at, distinct from the compiled child.
struct Site {
    keyword: &'static str,
    location: Location,
    absolute_location: Option<Arc<Uri<String>>>,
}

impl Site {
    fn new<F: Json>(ctx: &compiler::Context<F>, keyword: &'static str) -> Self {
        let location = ctx.location().join(keyword);
        Site {
            keyword,
            absolute_location: ctx.absolute_location(&location),
            location,
        }
    }
}

#[derive(Clone, Copy)]
enum CountFailure {
    TooFew { count: u64, exact: bool },
    TooMany { count: u64, exact: bool },
    Incompatible,
}

struct ContainsValidator<F: Json = SerdeJson> {
    node: SchemaNode<F>,
    min: u64,
    max: u64,
    min_site: Option<Site>,
    max_site: Option<Site>,
}

impl ContainsValidator {
    fn compile<'a, F: Json>(
        ctx: &compiler::Context<F>,
        schema: &'a Value,
        min: Option<u64>,
        max: Option<u64>,
    ) -> CompilationResult<'a, F> {
        let min_site = min.map(|_| Site::new(ctx, "minContains"));
        let max_site = max.map(|_| Site::new(ctx, "maxContains"));
        let ctx = ctx.new_at_location("contains");
        Ok(Box::new(ContainsValidator {
            node: compiler::compile(&ctx, ctx.as_resource_ref(schema))?,
            min: min.unwrap_or(1),
            max: max.unwrap_or(u64::MAX),
            min_site,
            max_site,
        }))
    }
}

impl<F: Json> ContainsValidator<F> {
    fn count_failure(&self, count: u64) -> Option<CountFailure> {
        if self.min > self.max {
            Some(CountFailure::Incompatible)
        } else if count > self.max {
            Some(CountFailure::TooMany { count, exact: true })
        } else if count < self.min {
            Some(CountFailure::TooFew { count, exact: true })
        } else {
            None
        }
    }

    fn length_failure(&self, length: u64) -> Option<CountFailure> {
        if self.min > self.max {
            Some(CountFailure::Incompatible)
        } else if length < self.min {
            Some(CountFailure::TooFew {
                count: length,
                exact: length == 0,
            })
        } else {
            None
        }
    }

    #[cold]
    fn diagnostic(&self, failure: CountFailure) -> Option<(&Site, String)> {
        match failure {
            CountFailure::TooFew { count, exact } => self.min_site.as_ref().map(|site| {
                let observed = if exact {
                    format!("Only {count}")
                } else {
                    format!("At most {count}")
                };
                (
                    site,
                    format!(
                        "{observed} array items match the given schema; at least {} are required",
                        self.min
                    ),
                )
            }),
            CountFailure::TooMany { count, exact } => {
                let site = self.max_site.as_ref().expect("an explicit maximum");
                let observed = if exact {
                    count.to_string()
                } else {
                    format!("At least {count}")
                };
                Some((
                    site,
                    format!(
                        "{observed} array items match the given schema; at most {} are allowed",
                        self.max
                    ),
                ))
            }
            CountFailure::Incompatible => {
                // With an implicit minimum, maxContains is the keyword that creates the conflict.
                let site = self
                    .min_site
                    .as_ref()
                    .or(self.max_site.as_ref())
                    .expect("an explicit conflicting bound");
                Some((
                    site,
                    format!(
                        "The minimum of {} matching array items exceeds the maximum of {}",
                        self.min, self.max
                    ),
                ))
            }
        }
    }

    #[cold]
    fn no_match<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
    ) -> ValidationError<'i> {
        let schema = self.node.location();
        ValidationError::contains(
            schema.clone(),
            crate::paths::capture_evaluation_path(tracker, schema),
            location.into(),
            instance.lazy_value(),
        )
    }

    #[cold]
    fn error<'i>(
        &self,
        failure: CountFailure,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
    ) -> ValidationError<'i> {
        if let Some((site, message)) = self.diagnostic(failure) {
            ValidationError::new(
                instance.lazy_value(),
                ValidationErrorKind::Custom {
                    keyword: site.keyword.to_owned(),
                    message,
                },
                location.into(),
                site.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &site.location),
            )
            .with_absolute_keyword_location(site.absolute_location.clone())
        } else {
            self.no_match(instance, location, tracker)
        }
    }
}

impl<F: Json> Validate<F> for ContainsValidator<F> {
    fn is_valid(&self, instance: &F::Node<'_>, ctx: &mut ValidationContext) -> bool {
        let Some(array) = instance.as_array() else {
            return true;
        };
        let length = array.len() as u64;
        if self.length_failure(length).is_some() {
            return false;
        }
        let can_exceed_max = length > self.max;
        if self.min == 0 && !can_exceed_max {
            return true;
        }
        let mut count = 0;
        for item in array.elements() {
            if self.node.is_valid(&item, ctx) {
                count += 1;
                if count > self.max {
                    return false;
                }
                if !can_exceed_max && count >= self.min {
                    return true;
                }
            }
        }
        count >= self.min
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        let Some(array) = instance.as_array() else {
            return Ok(());
        };
        let length = array.len() as u64;
        if let Some(failure) = self.length_failure(length) {
            return Err(self.error(failure, instance, location, tracker));
        }
        let can_exceed_max = length > self.max;
        if self.min == 0 && !can_exceed_max {
            return Ok(());
        }
        let mut count = 0;
        for (index, item) in array.elements().enumerate() {
            if self.node.is_valid(&item, ctx) {
                count += 1;
                if count > self.max {
                    let failure = CountFailure::TooMany {
                        count,
                        exact: index as u64 + 1 == length,
                    };
                    return Err(self.error(failure, instance, location, tracker));
                }
                if !can_exceed_max && count >= self.min {
                    return Ok(());
                }
            }
        }
        if let Some(failure) = self.count_failure(count) {
            Err(self.error(failure, instance, location, tracker))
        } else {
            Ok(())
        }
    }

    fn evaluate(
        &self,
        instance: &F::Node<'_>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> EvaluationResult {
        let Some(array) = instance.as_array() else {
            let mut result = EvaluationResult::valid_empty();
            result.annotate(Annotations::new(Value::Array(Vec::new())));
            return result;
        };
        let mut children = ChildList::default();
        let mut indices = Vec::new();
        for (index, item) in array.elements().enumerate() {
            let child =
                self.node
                    .evaluate_instance_below(&item, &location.push(index), tracker, ctx);
            if child.valid {
                indices.push(index);
                children.push(&mut ctx.arena, child);
            }
        }
        if let Some(failure) = self.count_failure(indices.len() as u64) {
            if let Some((site, message)) = self.diagnostic(failure) {
                let child = absorbed_error_node(
                    location,
                    tracker,
                    &site.location,
                    site.absolute_location.as_ref(),
                    ErrorDescription::new(site.keyword, message),
                    ctx,
                );
                children.push(&mut ctx.arena, child);
                EvaluationResult::Invalid {
                    errors: Vec::new(),
                    children,
                    annotations: Some(Annotations::new(Value::from(indices))),
                }
            } else {
                EvaluationResult::invalid_empty(vec![ErrorDescription::from_validation_error(
                    &self.no_match(instance, location, tracker),
                )])
            }
        } else {
            EvaluationResult::Valid {
                annotations: Some(Annotations::new(Value::from(indices))),
                children,
            }
        }
    }
}

#[inline]
pub(crate) fn compile<'a, F: Json>(
    ctx: &compiler::Context<F>,
    parent: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    match ctx.draft() {
        Draft::Draft4 | Draft::Draft6 | Draft::Draft7 => {
            Some(ContainsValidator::compile(ctx, schema, None, None))
        }
        Draft::Draft201909 | Draft::Draft202012 => compile_contains(ctx, parent, schema),
        _ => None,
    }
}

#[inline]
fn compile_contains<'a, F: Json>(
    ctx: &compiler::Context<F>,
    parent: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    // `minContains` and `maxContains` belong to the validation vocabulary.
    if !ctx.has_vocabulary(&Vocabulary::Validation) {
        return Some(ContainsValidator::compile(ctx, schema, None, None));
    }
    let min = match map_get_u64(parent, ctx, "minContains").transpose() {
        Ok(n) => n,
        Err(err) => return Some(Err(err)),
    };
    let max = match map_get_u64(parent, ctx, "maxContains").transpose() {
        Ok(n) => n,
        Err(err) => return Some(Err(err)),
    };

    Some(ContainsValidator::compile(ctx, schema, min, max))
}

#[cfg(test)]
mod tests {
    use crate::tests_util;
    use serde_json::{json, Value};
    use test_case::test_case;

    #[test]
    fn location() {
        tests_util::assert_schema_location(
            &json!({"contains": {"const": 2}}),
            &json!([]),
            "/contains",
        );
    }

    #[test]
    fn subschema_does_not_replace_a_sibling_keyword() {
        let schema = json!({
            "items": {"type": "object"},
            "contains": {"items": {"type": "null"}},
            "minContains": 0,
            "maxContains": 3
        });
        tests_util::is_valid(&schema, &json!([{}]));
        tests_util::is_not_valid(&schema, &json!([null]));
    }

    // `minContains` and `maxContains` are inert, so `contains` asks for one match.
    #[test_case(&json!({}); "no bounds")]
    #[test_case(&json!({"minContains": 2}); "min")]
    #[test_case(&json!({"maxContains": 1}); "max")]
    #[test_case(&json!({"minContains": 2, "maxContains": 1}); "min and max")]
    #[test_case(&json!({"minContains": 0}); "min zero")]
    fn contains_bounds_without_validation_vocabulary(bounds: &Value) {
        let mut schema = json!({"contains": {"items": false}});
        schema
            .as_object_mut()
            .expect("object schema")
            .extend(bounds.as_object().expect("object bounds").clone());
        let instances = [json!([]), json!([[]]), json!([[], []]), json!([[1], []])];
        assert_eq!(
            tests_util::outcomes_with_only_vocabulary("applicator", &schema, &instances),
            [
                (
                    false,
                    vec![(
                        "/contains".to_string(),
                        "None of [] are valid under the given schema".to_string()
                    )]
                ),
                (true, Vec::new()),
                (true, Vec::new()),
                (true, Vec::new()),
            ]
        );
    }

    #[test_case(&json!({}), &json!([2]), "/contains", "None of [2] are valid under the given schema"; "contains")]
    #[test_case(&json!({"minContains": 2}), &json!([1, 2]), "/minContains", "Only 1 array items match the given schema; at least 2 are required"; "minContains")]
    #[test_case(&json!({"maxContains": 1}), &json!([1, 1]), "/maxContains", "2 array items match the given schema; at most 1 are allowed"; "maxContains")]
    #[test_case(&json!({"maxContains": 1}), &json!([2]), "/contains", "None of [2] are valid under the given schema"; "maxContains without a match")]
    #[test_case(&json!({"minContains": 2, "maxContains": 3}), &json!([1, 2]), "/minContains", "Only 1 array items match the given schema; at least 2 are required"; "min of both")]
    #[test_case(&json!({"minContains": 2, "maxContains": 3}), &json!([1, 1, 1, 1]), "/maxContains", "4 array items match the given schema; at most 3 are allowed"; "max of both")]
    #[test_case(&json!({"minContains": 2}), &json!([1]), "/minContains", "At most 1 array items match the given schema; at least 2 are required"; "minimum exceeds length")]
    #[test_case(&json!({"maxContains": 1}), &json!([1, 1, 1]), "/maxContains", "At least 2 array items match the given schema; at most 1 are allowed"; "stops after exceeding maximum")]
    #[test_case(&json!({"maxContains": 0}), &json!([1]), "/maxContains", "The minimum of 1 matching array items exceeds the maximum of 0"; "zero maximum with implicit minimum")]
    fn error_locations(bounds: &Value, instance: &Value, schema_path: &str, message: &str) {
        let mut schema = bounds.clone();
        schema["contains"] = json!({"const": 1});
        tests_util::assert_error_locations(&schema, instance, &[(message, "", schema_path)]);
    }

    #[test]
    fn bounded_contains_locates_its_child_under_contains() {
        for bounds in [json!({"minContains": 1}), json!({"maxContains": 2})] {
            let mut schema = bounds;
            schema["contains"] = json!({"customProbe": true});
            let error = crate::options()
                .with_keyword("customProbe", |_, _, path| {
                    Err(crate::ValidationError::schema(path.to_string()))
                })
                .build(&schema)
                .expect_err("factory failure");
            assert_eq!(error.to_string(), "/contains/customProbe");
        }
    }

    #[test_case(&json!({}), &json!([1, "skip", 2]), &[0, 2]; "unbounded")]
    #[test_case(&json!({"minContains": 2}), &json!([1, "skip", 2]), &[0, 2]; "min")]
    #[test_case(&json!({"maxContains": 2}), &json!([1, "skip", 2]), &[0, 2]; "max")]
    #[test_case(&json!({"minContains": 1, "maxContains": 2}), &json!([1, "skip", 2]), &[0, 2]; "both")]
    #[test_case(&json!({"minContains": 0}), &json!(["skip"]), &[]; "min zero without matches")]
    #[test_case(&json!({"minContains": 0, "maxContains": 0}), &json!([]), &[]; "empty array with both bounds zero")]
    fn matching_children_and_indices(bounds: &Value, instance: &Value, indices: &[usize]) {
        for draft in [crate::Draft::Draft201909, crate::Draft::Draft202012] {
            let mut schema = bounds.clone();
            schema["contains"] = json!({"type": "integer", "title": "matched"});
            let validator = crate::options().with_draft(draft).build(&schema).unwrap();
            tests_util::is_valid_with(&validator, instance);
            let output = validator.evaluate(instance);
            let annotations = output.iter_annotations().collect::<Vec<_>>();
            let coverage = annotations
                .iter()
                .find(|entry| {
                    entry.schema_location == "/contains" && entry.instance_location.is_empty()
                })
                .unwrap();
            assert_eq!(coverage.annotations.value(), &json!(indices));
            let titles: Vec<_> = annotations
                .iter()
                .filter(|entry| {
                    entry.schema_location == "/contains" && !entry.instance_location.is_empty()
                })
                .map(|entry| {
                    (
                        entry.instance_location.to_string(),
                        entry.annotations.value(),
                    )
                })
                .collect();
            let title = json!({"title": "matched"});
            let expected: Vec<_> = indices
                .iter()
                .map(|idx| (format!("/{idx}"), &title))
                .collect();
            assert_eq!(titles, expected);
        }
    }

    #[test_case(&json!({"minContains": 2}), &json!([1, 2]), "minContains", "Only 1 array items match the given schema; at least 2 are required"; "minimum")]
    #[test_case(&json!({"maxContains": 1}), &json!([1, 1, 1]), "maxContains", "3 array items match the given schema; at most 1 are allowed"; "maximum with complete count")]
    #[test_case(&json!({"maxContains": 1}), &json!([2]), "contains", "None of [2] are valid under the given schema"; "implicit minimum")]
    fn evaluation_error_location(bounds: &Value, instance: &Value, keyword: &str, expected: &str) {
        let mut schema = bounds.clone();
        schema["contains"] = json!({"const": 1});
        let validator = crate::validator_for(&json!({
            "$id": "https://example.com/example",
            "$defs": {"array": schema},
            "$ref": "#/$defs/array",
        }))
        .unwrap();
        let output = validator.evaluate(instance);
        assert!(!output.is_valid());
        let mut errors = output.iter_errors();
        let error = errors.next().unwrap();
        let absolute = format!("https://example.com/example#/$defs/array/{keyword}");
        assert_eq!(error.absolute_keyword_location.unwrap().as_str(), absolute);
        assert!(error.instance_location.is_empty());
        assert_eq!(error.error.keyword(), keyword);
        assert_eq!(error.error.message(), expected);
        assert!(errors.next().is_none());
        let details = serde_json::to_value(output.list()).unwrap();
        assert!(details["details"].as_array().unwrap().iter().any(|unit| {
            unit["evaluationPath"] == format!("/$ref/{keyword}")
                && unit["schemaLocation"] == absolute
                && unit["errors"][keyword] == expected
        }));
    }

    #[test_case(&json!({"minContains": 0}), true; "unbounded maximum")]
    #[test_case(&json!({"minContains": 0, "maxContains": 4}), true; "length within maximum")]
    #[test_case(&json!({"minContains": 5}), false; "minimum exceeds length")]
    #[test_case(&json!({"minContains": 2, "maxContains": 1}), false; "conflicting bounds")]
    #[test_case(&json!({"maxContains": 0}), false; "conflicting implicit bound")]
    fn decisive_bounds_skip_boolean_child_work(bounds: &Value, valid: bool) {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let mut schema = bounds.clone();
        schema["contains"] = json!({"format": "count-check"});
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let validator = crate::options()
            .should_validate_formats(true)
            .with_format("count-check", move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
                true
            })
            .build(&schema)
            .unwrap();
        let instance = json!(["a", "b", "c", "d"]);
        assert_eq!(validator.is_valid(&instance), valid);
        assert_eq!(validator.validate(&instance).is_ok(), valid);
        assert_eq!(
            validator.iter_errors(&instance).count(),
            usize::from(!valid)
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(validator.evaluate(&instance).is_valid(), valid);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn malformed() {
        tests_util::assert_compile_error(
            &json!({"contains": 5}),
            "5 is not of types \"boolean\", \"object\"",
            "/contains",
        );
    }
}

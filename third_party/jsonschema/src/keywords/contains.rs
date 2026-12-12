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

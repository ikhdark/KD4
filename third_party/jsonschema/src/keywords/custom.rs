use crate::{
    error::ErrorInstance,
    paths::{capture_evaluation_path, LazyLocation, Location, RefTracker},
    validator::{Validate, ValidationContext},
    Json, Node, SerdeJson, ValidationError,
};
use serde_json::{Map, Value};
use std::sync::Arc;

pub(crate) struct CustomKeyword<F: Json> {
    inner: Box<dyn for<'i> Keyword<'i, F>>,
    location: Location,
    keyword: String,
}

impl<F: Json> CustomKeyword<F> {
    pub(crate) fn new(
        inner: Box<dyn for<'i> Keyword<'i, F>>,
        location: Location,
        keyword: String,
    ) -> Self {
        Self {
            inner,
            location,
            keyword,
        }
    }
}

impl<F: Json> Validate<F> for CustomKeyword<F> {
    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        instance_path: &LazyLocation,
        tracker: Option<&RefTracker>,
        _ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        self.inner.validate(instance.clone()).map_err(|err| {
            err.with_context(
                ErrorInstance::Single(instance.lazy_value()),
                instance_path,
                &self.location,
                capture_evaluation_path(tracker, &self.location),
                &self.keyword,
            )
        })
    }

    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        self.inner.is_valid(instance.clone())
    }

    fn collect_errors<'i>(
        &self,
        instance: &F::Node<'i>,
        instance_path: &LazyLocation,
        tracker: Option<&RefTracker>,
        _ctx: &mut ValidationContext,
        errors: &mut Vec<ValidationError<'i>>,
    ) {
        let mut inner_errors = self.inner.iter_errors(instance.clone()).peekable();
        let Some(first) = inner_errors.next() else {
            return;
        };
        let adapt = |err: ValidationError<'i>, value| {
            err.with_context(
                value,
                instance_path,
                &self.location,
                capture_evaluation_path(tracker, &self.location),
                &self.keyword,
            )
        };
        let value = instance.lazy_value();
        if inner_errors.peek().is_none() {
            errors.push(adapt(first, ErrorInstance::Single(value)));
        } else {
            let value = Arc::new(value);
            errors.extend(std::iter::once(first).chain(inner_errors).map(|err| {
                adapt(err, ErrorInstance::Shared(Arc::clone(&value)))
            }));
        }
    }
}

/// Trait for implementing custom keyword validators.
///
/// Custom keywords extend JSON Schema validation with domain-specific rules. `F` selects the
/// instance representation the keyword operates on; the default is `serde_json`. The `'i`
/// lifetime is the validated instance's; implementations are generic over it
/// (`impl<'i> Keyword<'i> for ...`).
///
/// # Example
///
/// ```rust
/// use jsonschema::{Keyword, ValidationError};
/// use serde_json::Value;
///
/// struct EvenNumberValidator;
///
/// impl<'i> Keyword<'i> for EvenNumberValidator {
///     fn validate(&self, instance: &'i Value) -> Result<(), ValidationError<'i>> {
///         if self.is_valid(instance) {
///             Ok(())
///         } else {
///             Err(ValidationError::custom("number must be even"))
///         }
///     }
///
///     fn is_valid(&self, instance: &'i Value) -> bool {
///         instance.as_u64().is_none_or(|number| number % 2 == 0)
///     }
/// }
/// ```
///
/// A keyword written against the [`Node`] accessors works for every representation:
///
/// ```rust
/// use jsonschema::{
///     json::{Json, JsonNumber, Node},
///     Keyword, ValidationError,
/// };
///
/// struct EvenNumberValidator;
///
/// impl<'i, F: Json> Keyword<'i, F> for EvenNumberValidator {
///     fn validate(&self, instance: F::Node<'i>) -> Result<(), ValidationError<'i>> {
///         if Keyword::<F>::is_valid(self, instance) {
///             Ok(())
///         } else {
///             Err(ValidationError::custom("number must be even"))
///         }
///     }
///
///     fn is_valid(&self, instance: F::Node<'i>) -> bool {
///         instance
///             .as_number()
///             .and_then(|number| number.as_u64())
///             .is_none_or(|number| number % 2 == 0)
///     }
/// }
/// ```
pub trait Keyword<'i, F: Json = SerdeJson>: Send + Sync {
    /// Validate an instance against this custom keyword.
    ///
    /// Use [`ValidationError::custom`] for error messages. Path information
    /// (`instance_path` and `schema_path`) is filled in automatically.
    ///
    /// # Errors
    ///
    /// Returns a [`ValidationError`] if the instance is invalid.
    fn validate(&self, instance: F::Node<'i>) -> Result<(), ValidationError<'i>>;

    /// Check validity without collecting error details.
    ///
    /// [`Validator::is_valid`](crate::Validator::is_valid) calls this instead of
    /// [`validate`](Keyword::validate), so the two must agree on every instance.
    /// A keyword that carries state across calls must update it in both.
    fn is_valid(&self, instance: F::Node<'i>) -> bool;

    /// Validate an instance, yielding every error at once.
    ///
    /// Override this to report multiple problems from a single keyword. The
    /// default yields at most one error, from [`validate`](Keyword::validate).
    fn iter_errors(
        &self,
        instance: F::Node<'i>,
    ) -> Box<dyn Iterator<Item = ValidationError<'i>> + 'i> {
        Box::new(self.validate(instance).err().into_iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FailTwice;

    impl<'i> Keyword<'i> for FailTwice {
        fn validate(&self, _: &'i Value) -> Result<(), ValidationError<'i>> {
            Err(ValidationError::custom("first"))
        }

        fn is_valid(&self, _: &'i Value) -> bool {
            false
        }

        fn iter_errors(
            &self,
            _: &'i Value,
        ) -> Box<dyn Iterator<Item = ValidationError<'i>> + 'i> {
            let errors: [ValidationError<'i>; 2] = [
                ValidationError::custom("first"),
                ValidationError::custom("second"),
            ];
            Box::new(errors.into_iter())
        }
    }

    #[test]
    fn custom_errors_share_instance_and_keep_reference_routes() {
        let schema = json!({
            "$defs": {"target": {"auditKeyword": true}},
            "properties": {
                "left": {"$ref": "#/$defs/target"},
                "right": {"$ref": "#/$defs/target"},
            },
        });
        let validator = crate::options()
            .with_keyword("auditKeyword", |_, _, _| Ok(Box::new(FailTwice)))
            .build(&schema)
            .unwrap();
        let input = json!({"left": {"nested": [1]}, "right": {"nested": [2]}});
        let single = validator.validate(&input).unwrap_err();
        assert_eq!(single.evaluation_path().as_str(), "/properties/left/$ref/auditKeyword");

        let errors: Vec<_> = validator.iter_errors(&input).collect();
        assert_eq!(errors.len(), 4);
        for (pair, route) in errors.chunks_exact(2).zip(["left", "right"]) {
            let expected = format!("/properties/{route}/$ref/auditKeyword");
            assert_eq!(pair[0].schema_path().as_str(), "/$defs/target/auditKeyword");
            assert_eq!(pair[0].evaluation_path().as_str(), expected);
            assert_eq!(pair[1].evaluation_path().as_str(), expected);
            assert!(std::ptr::eq(pair[0].instance(), pair[1].instance()));
            assert_eq!(&**pair[0].instance(), &input[route]);
        }
    }
}

pub(crate) trait KeywordFactory<F: Json>: Send + Sync {
    fn init<'a>(
        &self,
        parent: &'a Map<String, Value>,
        schema: &'a Value,
        schema_path: Location,
        keyword: &str,
    ) -> Result<Box<dyn for<'i> Keyword<'i, F>>, ValidationError<'a>>;
}

impl<F: Json, Func> KeywordFactory<F> for Func
where
    Func: for<'a> Fn(
            &'a Map<String, Value>,
            &'a Value,
            Location,
        ) -> Result<Box<dyn for<'i> Keyword<'i, F>>, ValidationError<'a>>
        + Send
        + Sync,
{
    fn init<'a>(
        &self,
        parent: &'a Map<String, Value>,
        schema: &'a Value,
        schema_path: Location,
        keyword: &str,
    ) -> Result<Box<dyn for<'i> Keyword<'i, F>>, ValidationError<'a>> {
        self(parent, schema, schema_path.clone())
            .map_err(|err| err.with_schema_context(schema, schema_path, keyword))
    }
}

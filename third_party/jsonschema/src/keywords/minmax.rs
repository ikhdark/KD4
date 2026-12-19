use crate::{
    compiler,
    error::ValidationError,
    keywords::CompilationResult,
    numeric,
    paths::{LazyLocation, Location, RefTracker},
    types::JsonType,
    validator::{Validate, ValidationContext},
    Json, LazyInstance, Node,
};
use num_cmp::NumCmp;
use serde_json::{Map, Value};
use std::borrow::Cow;

macro_rules! define_numeric_keywords {
    ($($struct_name:ident => $fn_name:path => $error_fn_name:ident),* $(,)?) => {
        $(
            #[derive(Debug, Clone, PartialEq)]
            pub(crate) struct $struct_name<T> {
                pub(super) limit: T,
                limit_val: Value,
                location: Location,
            }

            impl<T> From<(T, Value, Location)> for $struct_name<T> {
                fn from((limit, limit_val, location): (T, Value, Location)) -> Self {
                    Self { limit, limit_val, location }
                }
            }

            impl<T, F> Validate<F> for $struct_name<T>
            where
                T: Copy + Send + Sync + num_traits::ToPrimitive,
                u64: NumCmp<T>,
                i64: NumCmp<T>,
                f64: NumCmp<T>,
                F: Json,
            {
                fn validate<'i>(
                    &self,
                    instance: &F::Node<'i>,
                    location: &LazyLocation,
                    tracker: Option<&RefTracker>,
                    ctx: &mut ValidationContext,
                ) -> Result<(), ValidationError<'i>> {
                    if Validate::<F>::is_valid(self, instance, ctx) {
                        Ok(())
                    } else {
                        Err(ValidationError::$error_fn_name(
                            self.location.clone(),
                            crate::paths::capture_evaluation_path(tracker, &self.location),
                            location.into(),
                            instance.lazy_value(),
                            self.limit_val.clone(),
                        ))
                    }
                }

                fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
                    if let Some(item) = instance.as_number() {
                        $fn_name(&item, self.limit)
                    } else {
                        true
                    }
                }
            }
        )*
    };
}

define_numeric_keywords!(
    Minimum => numeric::ge => minimum,
    Maximum => numeric::le => maximum,
    ExclusiveMinimum => numeric::gt => exclusive_minimum,
    ExclusiveMaximum => numeric::lt => exclusive_maximum,
);

#[cfg(feature = "arbitrary-precision")]
pub(crate) mod bigint_validators {
    use jsonschema_value::JsonNumber;

    use super::{
        numeric, Json, LazyLocation, Location, Node, RefTracker, Validate, ValidationContext,
        ValidationError, Value,
    };
    use crate::numeric::bignum::{
        i64_ge_bigfrac, i64_ge_bigint, i64_gt_bigfrac, i64_gt_bigint, i64_le_bigfrac,
        i64_le_bigint, i64_lt_bigfrac, i64_lt_bigint, past_digit_budget, try_parse_bigfraction,
        u64_ge_bigfrac, u64_ge_bigint, u64_gt_bigfrac, u64_gt_bigint, u64_le_bigfrac,
        u64_le_bigint, u64_lt_bigfrac, u64_lt_bigint, Decimal,
    };
    use num_bigint::BigInt;

    macro_rules! define_bigint_validator {
        ($struct_name:ident, $u64_cmp:path, $i64_cmp:path, $bigint_op:tt, $error_fn:ident) => {
            #[derive(Debug, Clone, PartialEq)]
            pub(crate) struct $struct_name {
                pub(super) limit: BigInt,
                pub(super) limit_val: Value,
                pub(super) location: Location,
            }

            impl $struct_name {
                pub(crate) fn new(limit: BigInt, limit_val: Value, location: Location) -> Self {
                    Self { limit, limit_val, location }
                }
            }

            impl<F: Json> Validate<F> for $struct_name {
                fn validate<'i>(
                    &self,
                    instance: &F::Node<'i>,
                    location: &LazyLocation,
                    tracker: Option<&RefTracker>,
                    ctx: &mut ValidationContext,
                ) -> Result<(), ValidationError<'i>> {
                    if Validate::<F>::is_valid(self, instance, ctx) {
                        Ok(())
                    } else {
                        Err(ValidationError::$error_fn(
                            self.location.clone(),
                            crate::paths::capture_evaluation_path(tracker, &self.location),
                            location.into(),
                            instance.lazy_value(),
                            self.limit_val.clone(),
                        ))
                    }
                }

                fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut  ValidationContext) -> bool {
                    if let Some(item) = instance.as_number() {
                        if let Some(instance) = past_digit_budget(&item.as_str()) {
                            return instance $bigint_op Decimal::of_integer(&self.limit);
                        }
                        // Try to parse instance as BigInt first
                        if let Some(instance_bigint) = numeric::bignum::try_parse_bigint(&item.to_number()) {
                            // Both are BigInt - direct comparison
                            instance_bigint $bigint_op self.limit
                        } else if let Some(v) = item.as_u64() {
                            $u64_cmp(v, &self.limit)
                        } else if let Some(v) = item.as_i64() {
                            $i64_cmp(v, &self.limit)
                        } else {
                            // A finite f64 can already have rounded onto the integer limit.
                            // Compare the adapter's decimal text instead.
                            Decimal::parse(&item.as_str()) $bigint_op Decimal::of_integer(&self.limit)
                        }
                    } else {
                        true
                    }
                }
            }
        };
    }

    define_bigint_validator!(
        BigIntMinimum,
        u64_ge_bigint,
        i64_ge_bigint,
        >=,
        minimum
    );
    define_bigint_validator!(
        BigIntMaximum,
        u64_le_bigint,
        i64_le_bigint,
        <=,
        maximum
    );
    define_bigint_validator!(
        BigIntExclusiveMinimum,
        u64_gt_bigint,
        i64_gt_bigint,
        >,
        exclusive_minimum
    );
    define_bigint_validator!(
        BigIntExclusiveMaximum,
        u64_lt_bigint,
        i64_lt_bigint,
        <,
        exclusive_maximum
    );

    // BigFraction validators for arbitrary precision floats
    use fraction::BigFraction;

    macro_rules! define_bigfrac_validator {
        ($struct_name:ident, $u64_cmp:path, $i64_cmp:path, $bigfrac_op:tt, $error_fn:ident) => {
            #[derive(Debug, Clone, PartialEq)]
            pub(crate) struct $struct_name {
                pub(super) limit: BigFraction,
                pub(super) limit_val: Value,
                pub(super) location: Location,
            }

            impl $struct_name {
                pub(crate) fn new(limit: BigFraction, limit_val: Value, location: Location) -> Self {
                    Self { limit, limit_val, location }
                }
            }

            impl<F: Json> Validate<F> for $struct_name {
                fn validate<'i>(
                    &self,
                    instance: &F::Node<'i>,
                    location: &LazyLocation,
                    tracker: Option<&RefTracker>,
                    ctx: &mut ValidationContext,
                ) -> Result<(), ValidationError<'i>> {
                    if Validate::<F>::is_valid(self, instance, ctx) {
                        Ok(())
                    } else {
                        Err(ValidationError::$error_fn(
                            self.location.clone(),
                            crate::paths::capture_evaluation_path(tracker, &self.location),
                            location.into(),
                            instance.lazy_value(),
                            self.limit_val.clone(),
                        ))
                    }
                }

                fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut  ValidationContext) -> bool {
                    if let Some(item) = instance.as_number() {
                        if let Some(instance) = past_digit_budget(&item.as_str()) {
                            return instance $bigfrac_op Decimal::parse(self.limit_val.as_number().expect("numeric limit").as_str());
                        }
                        // Try to parse instance as BigFraction for exact precision
                        if let Some(instance_bigfrac) = try_parse_bigfraction(&item.to_number()) {
                            // Both are BigFraction - direct comparison
                            instance_bigfrac $bigfrac_op self.limit
                        } else if let Some(v) = item.as_u64() {
                            $u64_cmp(v, &self.limit)
                        } else if let Some(v) = item.as_i64() {
                            $i64_cmp(v, &self.limit)
                        } else if let Some(instance_bigint) = numeric::bignum::try_parse_bigint(&item.to_number()) {
                            // An integer past i64 is exact as a BigInt, while f64 rounds it onto
                            // limits only a fractional digit separates it from.
                            numeric::bignum::whole(instance_bigint) $bigfrac_op self.limit
                        } else {
                            let limit = self.limit_val.as_number().expect("numeric limit");
                            Decimal::parse(&item.as_str()) $bigfrac_op Decimal::parse(limit.as_str())
                        }
                    } else {
                        true
                    }
                }
            }
        };
    }

    define_bigfrac_validator!(
        BigFracMinimum,
        u64_ge_bigfrac,
        i64_ge_bigfrac,
        >=,
        minimum
    );
    define_bigfrac_validator!(
        BigFracMaximum,
        u64_le_bigfrac,
        i64_le_bigfrac,
        <=,
        maximum
    );
    define_bigfrac_validator!(
        BigFracExclusiveMinimum,
        u64_gt_bigfrac,
        i64_gt_bigfrac,
        >,
        exclusive_minimum
    );
    define_bigfrac_validator!(
        BigFracExclusiveMaximum,
        u64_lt_bigfrac,
        i64_lt_bigfrac,
        <,
        exclusive_maximum
    );

    // Limits with more digits than exact arithmetic takes on.
    macro_rules! define_decimal_validator {
        ($struct_name:ident, $op:tt, $error_fn:ident) => {
            #[derive(Debug, Clone, PartialEq)]
            pub(crate) struct $struct_name {
                pub(super) limit: Decimal,
                pub(super) limit_val: Value,
                pub(super) location: Location,
            }

            impl $struct_name {
                pub(crate) fn new(limit: Decimal, limit_val: Value, location: Location) -> Self {
                    Self { limit, limit_val, location }
                }
            }

            impl<F: Json> Validate<F> for $struct_name {
                fn validate<'i>(
                    &self,
                    instance: &F::Node<'i>,
                    location: &LazyLocation,
                    tracker: Option<&RefTracker>,
                    ctx: &mut ValidationContext,
                ) -> Result<(), ValidationError<'i>> {
                    if Validate::<F>::is_valid(self, instance, ctx) {
                        Ok(())
                    } else {
                        Err(ValidationError::$error_fn(
                            self.location.clone(),
                            crate::paths::capture_evaluation_path(tracker, &self.location),
                            location.into(),
                            instance.lazy_value(),
                            self.limit_val.clone(),
                        ))
                    }
                }

                fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
                    instance
                        .as_number()
                        .is_none_or(|item| Decimal::parse(&item.as_str()) $op self.limit)
                }
            }
        };
    }

    define_decimal_validator!(DecimalMinimum, >=, minimum);
    define_decimal_validator!(DecimalMaximum, <=, maximum);
    define_decimal_validator!(DecimalExclusiveMinimum, >, exclusive_minimum);
    define_decimal_validator!(DecimalExclusiveMaximum, <, exclusive_maximum);
}

#[inline]
fn create_validator<T, V, F: Json>(
    ctx: &compiler::Context<F>,
    keyword: &str,
    limit: T,
    schema: &Value,
) -> CompilationResult<'static, F>
where
    V: From<(T, Value, Location)> + Validate<F> + 'static,
{
    let location = ctx.location().join(keyword);
    Ok(Box::new(V::from((limit, schema.clone(), location))))
}

fn number_type_error<'a, F: Json>(
    ctx: &compiler::Context<F>,
    keyword: &str,
    schema: &'a Value,
) -> CompilationResult<'a, F> {
    let location = ctx.location().join(keyword);
    Err(ValidationError::single_type_error(
        location.clone(),
        location,
        Location::new(),
        LazyInstance::Ready(Cow::Borrowed(schema)),
        JsonType::Number,
    ))
}

/// Convert a bound only when its magnitude has a finite, non-underflowed representation.
pub(super) fn checked_float_bound(number: &serde_json::Number) -> Option<f64> {
    let value = number.as_f64()?;
    if !value.is_finite() {
        return None;
    }
    if value == 0.0 {
        let text = jsonschema_value::JsonNumber::as_str(number);
        let significand = text.split(['e', 'E']).next().unwrap_or(&text);
        if significand.bytes().any(|byte| matches!(byte, b'1'..=b'9')) {
            return None;
        }
    }
    Some(value)
}

pub(super) fn number_range_error<'a, F: Json>(
    ctx: &compiler::Context<F>,
    keyword: &str,
    schema: &'a Value,
) -> CompilationResult<'a, F> {
    Err(ValidationError::schema("numeric constraint is outside the supported range")
        .with_schema_context(schema, ctx.location().join(keyword), keyword))
}

macro_rules! create_numeric_validator {
    ($validator_type:ident, $ctx:expr, $keyword:expr, $schema_keyword:expr, $limit:expr, $schema:expr) => {{
        // Even a u64/i64 bound can lie between two f64 values. A decimal
        // instance rounded to either neighbour may be on the wrong side.
        #[cfg(feature = "arbitrary-precision")]
        if let Some(result) = create_bigint_validator($ctx, $keyword, $limit, $schema) {
            return Some(result);
        }
        if let Some(limit) = $limit.as_u64() {
            Some(create_validator::<_, $validator_type<u64>, _>(
                $ctx, $keyword, limit, $schema,
            ))
        } else if let Some(limit) = $limit.as_i64() {
            Some(create_validator::<_, $validator_type<i64>, _>(
                $ctx, $keyword, limit, $schema,
            ))
        } else {
            if let Some(limit_f64) = checked_float_bound($limit) {
                Some(create_validator::<_, $validator_type<f64>, _>(
                    $ctx, $keyword, limit_f64, $schema,
                ))
            } else {
                Some(number_range_error($ctx, $schema_keyword, $schema))
            }
        }
    }};
}

#[cfg(feature = "arbitrary-precision")]
fn create_bigint_validator<F: Json>(
    ctx: &compiler::Context<F>,
    keyword: &str,
    limit: &serde_json::Number,
    schema: &Value,
) -> Option<CompilationResult<'static, F>> {
    use bigint_validators::{
        BigFracExclusiveMaximum, BigFracExclusiveMinimum, BigFracMaximum, BigFracMinimum,
        BigIntExclusiveMaximum, BigIntExclusiveMinimum, BigIntMaximum, BigIntMinimum,
        DecimalExclusiveMaximum, DecimalExclusiveMinimum, DecimalMaximum, DecimalMinimum,
    };

    if let Some(decimal_limit) = numeric::bignum::past_digit_budget(limit.as_str()) {
        let location = ctx.location().join(keyword);
        let validator: Box<dyn Validate<F>> = match keyword {
            "minimum" => Box::new(DecimalMinimum::new(decimal_limit, schema.clone(), location)),
            "maximum" => Box::new(DecimalMaximum::new(decimal_limit, schema.clone(), location)),
            "exclusiveMinimum" => Box::new(DecimalExclusiveMinimum::new(
                decimal_limit,
                schema.clone(),
                location,
            )),
            "exclusiveMaximum" => Box::new(DecimalExclusiveMaximum::new(
                decimal_limit,
                schema.clone(),
                location,
            )),
            _ => return None,
        };
        return Some(Ok(validator));
    }

    // Try BigInt first for large integers
    if let Some(bigint_limit) = numeric::bignum::try_parse_bigint(limit) {
        let location = ctx.location().join(keyword);
        let validator: Box<dyn Validate<F>> = match keyword {
            "minimum" => Box::new(BigIntMinimum::new(bigint_limit, schema.clone(), location)),
            "maximum" => Box::new(BigIntMaximum::new(bigint_limit, schema.clone(), location)),
            "exclusiveMinimum" => Box::new(BigIntExclusiveMinimum::new(
                bigint_limit,
                schema.clone(),
                location,
            )),
            "exclusiveMaximum" => Box::new(BigIntExclusiveMaximum::new(
                bigint_limit,
                schema.clone(),
                location,
            )),
            _ => return None,
        };
        return Some(Ok(validator));
    }

    // If not a BigInt, try BigFraction for exact decimal precision
    if let Some(bigfrac_limit) = numeric::bignum::try_parse_bigfraction(limit) {
        let location = ctx.location().join(keyword);
        let validator: Box<dyn Validate<F>> = match keyword {
            "minimum" => Box::new(BigFracMinimum::new(bigfrac_limit, schema.clone(), location)),
            "maximum" => Box::new(BigFracMaximum::new(bigfrac_limit, schema.clone(), location)),
            "exclusiveMinimum" => Box::new(BigFracExclusiveMinimum::new(
                bigfrac_limit,
                schema.clone(),
                location,
            )),
            "exclusiveMaximum" => Box::new(BigFracExclusiveMaximum::new(
                bigfrac_limit,
                schema.clone(),
                location,
            )),
            _ => return None,
        };
        return Some(Ok(validator));
    }

    None
}

#[inline]
pub(crate) fn compile_minimum<'a, F: Json>(
    ctx: &compiler::Context<F>,
    _: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    match schema {
        Value::Number(limit) => create_numeric_validator!(Minimum, ctx, "minimum", "minimum", limit, schema),
        _ => Some(number_type_error(ctx, "minimum", schema)),
    }
}

#[inline]
pub(crate) fn compile_maximum<'a, F: Json>(
    ctx: &compiler::Context<F>,
    _: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    match schema {
        Value::Number(limit) => create_numeric_validator!(Maximum, ctx, "maximum", "maximum", limit, schema),
        _ => Some(number_type_error(ctx, "maximum", schema)),
    }
}

#[inline]
pub(crate) fn compile_exclusive_minimum<'a, F: Json>(
    ctx: &compiler::Context<F>,
    parent: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    let schema_keyword = if parent.get("exclusiveMinimum") == Some(&Value::Bool(true)) {
        "minimum" // Draft 4 stores the bound under this keyword.
    } else {
        "exclusiveMinimum"
    };
    match schema {
        Value::Number(limit) => {
            create_numeric_validator!(ExclusiveMinimum, ctx, "exclusiveMinimum", schema_keyword, limit, schema)
        }
        _ => Some(number_type_error(ctx, "exclusiveMinimum", schema)),
    }
}

#[inline]
pub(crate) fn compile_exclusive_maximum<'a, F: Json>(
    ctx: &compiler::Context<F>,
    parent: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    let schema_keyword = if parent.get("exclusiveMaximum") == Some(&Value::Bool(true)) {
        "maximum" // Draft 4 stores the bound under this keyword.
    } else {
        "exclusiveMaximum"
    };
    match schema {
        Value::Number(limit) => {
            create_numeric_validator!(ExclusiveMaximum, ctx, "exclusiveMaximum", schema_keyword, limit, schema)
        }
        _ => Some(number_type_error(ctx, "exclusiveMaximum", schema)),
    }
}

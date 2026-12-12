use crate::{
    compiler,
    error::ValidationError,
    keywords::{
        minmax::{checked_float_bound, number_range_error},
        CompilationResult,
    },
    numeric,
    paths::{LazyLocation, Location, RefTracker},
    types::JsonType,
    validator::{Validate, ValidationContext},
    Json, LazyInstance, Node,
};
use jsonschema_value::JsonNumber;
use serde_json::{Map, Value};
use std::{borrow::Cow, num::NonZeroU64};

pub(crate) struct MultipleOfFloatValidator {
    multiple_of: f64,
    #[cfg(feature = "arbitrary-precision")]
    original_value: serde_json::Number,
    location: Location,
}

impl MultipleOfFloatValidator {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(
        multiple_of: f64,
        #[cfg(feature = "arbitrary-precision")] original_value: &serde_json::Number,
        location: Location,
    ) -> CompilationResult<'a, F> {
        Ok(Box::new(MultipleOfFloatValidator {
            multiple_of,
            #[cfg(feature = "arbitrary-precision")]
            original_value: original_value.clone(),
            location,
        }))
    }
}

impl<F: Json> Validate<F> for MultipleOfFloatValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        if let Some(item) = instance.as_number() {
            numeric::is_multiple_of_float(&item, self.multiple_of)
        } else {
            true
        }
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if !Validate::<F>::is_valid(self, instance, ctx) {
            #[cfg(feature = "arbitrary-precision")]
            {
                return Err(ValidationError::multiple_of(
                    self.location.clone(),
                    crate::paths::capture_evaluation_path(tracker, &self.location),
                    location.into(),
                    instance.lazy_value(),
                    Value::Number(self.original_value.clone()),
                ));
            }
            #[cfg(not(feature = "arbitrary-precision"))]
            {
                return Err(ValidationError::multiple_of(
                    self.location.clone(),
                    crate::paths::capture_evaluation_path(tracker, &self.location),
                    location.into(),
                    instance.lazy_value(),
                    self.multiple_of,
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum IntegralDivisor {
    Uint(NonZeroU64),
    Float(f64),
}

pub(crate) struct MultipleOfIntegerValidator {
    multiple_of: IntegralDivisor,
    original_value: serde_json::Number,
    location: Location,
}

impl MultipleOfIntegerValidator {
    #[inline]
    fn compile<'a, F: Json>(
        multiple_of: IntegralDivisor,
        original_value: &serde_json::Number,
        location: Location,
    ) -> CompilationResult<'a, F> {
        Ok(Box::new(MultipleOfIntegerValidator {
            multiple_of,
            original_value: original_value.clone(),
            location,
        }))
    }
}

impl<F: Json> Validate<F> for MultipleOfIntegerValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        let Some(item) = instance.as_number() else {
            return true;
        };
        match self.multiple_of {
            IntegralDivisor::Float(divisor) => numeric::is_multiple_of_integer(&item, divisor),
            IntegralDivisor::Uint(divisor) => {
                if let Some(value) = item.as_u64() {
                    value % divisor == 0
                } else if let Some(value) = item.as_i64() {
                    value.unsigned_abs() % divisor == 0
                } else if divisor.get() <= 1_u64 << 53 {
                    #[allow(clippy::cast_precision_loss)] // This range is exact in f64.
                    numeric::is_multiple_of_integer(&item, divisor.get() as f64)
                } else {
                    decimal_is_multiple_of_uint(&item.as_str(), divisor)
                }
            }
        }
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if !Validate::<F>::is_valid(self, instance, ctx) {
            #[cfg(feature = "arbitrary-precision")]
            let multiple_of = Value::Number(self.original_value.clone());
            #[cfg(not(feature = "arbitrary-precision"))]
            let multiple_of = self.original_value.as_f64().expect("compiled finite divisor");
            return Err(ValidationError::multiple_of(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
                multiple_of,
            ));
        }
        Ok(())
    }
}

/// Divide the written decimal coefficient modulo a large u64 divisor without rounding it
/// through binary64 or expanding a scientific exponent into a string of zeros.
fn decimal_is_multiple_of_uint(text: &str, divisor: NonZeroU64) -> bool {
    use fraction::{BigInt, BigUint};

    let text = text.strip_prefix('-').unwrap_or(text);
    let (significand, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (whole, fraction) = significand.split_once('.').unwrap_or((significand, ""));
    let fraction = fraction.trim_end_matches('0');
    let whole = whole.trim_start_matches('0');
    let (whole, adjustment) = if fraction.is_empty() {
        let trimmed = whole.trim_end_matches('0');
        (trimmed, (whole.len() - trimmed.len()) as i128)
    } else {
        (whole, -(fraction.len() as i128))
    };

    if whole.is_empty() && fraction.is_empty() {
        return true;
    }
    let Ok(exponent) = exponent.parse::<BigInt>() else {
        return false;
    };
    let Ok(shift) = BigUint::try_from(exponent + adjustment) else {
        // The nonzero coefficient has no trailing zeros: a negative shift is nonintegral.
        return false;
    };
    let divisor = u128::from(divisor.get());
    let remainder = whole
        .bytes()
        .chain(fraction.bytes())
        .fold(0_u128, |rest, byte| (rest * 10 + u128::from(byte - b'0')) % divisor);
    if remainder == 0 {
        return true;
    }
    let modulus = BigUint::from(divisor);
    let scale = BigUint::from(10_u8).modpow(&shift, &modulus);
    BigUint::from(remainder) * scale % modulus == BigUint::ZERO
}

#[cfg(feature = "arbitrary-precision")]
pub(crate) struct MultipleOfBigIntValidator {
    multiple_of: num_bigint::BigInt,
    original_value: serde_json::Number,
    location: Location,
}

#[cfg(feature = "arbitrary-precision")]
impl MultipleOfBigIntValidator {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(
        multiple_of: num_bigint::BigInt,
        original_value: &serde_json::Number,
        location: Location,
    ) -> CompilationResult<'a, F> {
        Ok(Box::new(MultipleOfBigIntValidator {
            multiple_of,
            original_value: original_value.clone(),
            location,
        }))
    }
}

#[cfg(feature = "arbitrary-precision")]
impl<F: Json> Validate<F> for MultipleOfBigIntValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        use num_bigint::BigInt;
        use numeric::bignum::Decimal;

        if let Some(item) = instance.as_number() {
            if let Some(instance) = numeric::bignum::past_digit_budget(&item.as_str()) {
                return instance.is_multiple_of(&Decimal::of_integer(&self.multiple_of));
            }
            if let Some(instance_bigint) = numeric::bignum::try_parse_bigint(&item.to_number()) {
                numeric::bignum::is_multiple_of_bigint(&instance_bigint, &self.multiple_of)
            } else if let Some(v) = item.as_u64() {
                numeric::bignum::is_multiple_of_bigint(&BigInt::from(v), &self.multiple_of)
            } else if let Some(v) = item.as_i64() {
                numeric::bignum::is_multiple_of_bigint(&BigInt::from(v), &self.multiple_of)
            } else {
                // Even Some(0.0) can be an underflowed nonzero decimal. Never infer
                // integrality from the rounded value.
                Decimal::parse(&item.as_str()).is_multiple_of(&Decimal::of_integer(&self.multiple_of))
            }
        } else {
            true
        }
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if !Validate::<F>::is_valid(self, instance, ctx) {
            return Err(ValidationError::multiple_of(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
                Value::Number(self.original_value.clone()),
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "arbitrary-precision")]
pub(crate) struct MultipleOfBigFracValidator {
    multiple_of: fraction::BigFraction,
    original_value: serde_json::Number,
    location: Location,
}

#[cfg(feature = "arbitrary-precision")]
impl MultipleOfBigFracValidator {
    #[inline]
    pub(crate) fn compile<'a, F: Json>(
        multiple_of: fraction::BigFraction,
        original_value: &serde_json::Number,
        location: Location,
    ) -> CompilationResult<'a, F> {
        Ok(Box::new(MultipleOfBigFracValidator {
            multiple_of,
            original_value: original_value.clone(),
            location,
        }))
    }
}

#[cfg(feature = "arbitrary-precision")]
impl<F: Json> Validate<F> for MultipleOfBigFracValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        use numeric::bignum::Decimal;
        if let Some(item) = instance.as_number() {
            if let Some(instance) = numeric::bignum::past_digit_budget(&item.as_str()) {
                return instance.is_multiple_of(&Decimal::parse(self.original_value.as_str()));
            }
            // Try to parse instance as BigFraction for exact precision
            if let Some(instance_bigfrac) =
                numeric::bignum::try_parse_bigfraction(&item.to_number())
            {
                numeric::bignum::is_multiple_of_bigfrac(&instance_bigfrac, &self.multiple_of)
            } else if let Some(instance_bigint) =
                numeric::bignum::try_parse_bigint(&item.to_number())
            {
                let value_frac = numeric::bignum::whole(instance_bigint);
                numeric::bignum::is_multiple_of_bigfrac(&value_frac, &self.multiple_of)
            } else if let Some(v) = item.as_u64() {
                let v_frac = fraction::BigFraction::from(v);
                numeric::bignum::is_multiple_of_bigfrac(&v_frac, &self.multiple_of)
            } else if let Some(v) = item.as_i64() {
                let v_frac = fraction::BigFraction::from(v);
                numeric::bignum::is_multiple_of_bigfrac(&v_frac, &self.multiple_of)
            } else {
                Decimal::parse(&item.as_str())
                    .is_multiple_of(&Decimal::parse(self.original_value.as_str()))
            }
        } else {
            true
        }
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if !Validate::<F>::is_valid(self, instance, ctx) {
            return Err(ValidationError::multiple_of(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
                Value::Number(self.original_value.clone()),
            ));
        }
        Ok(())
    }
}

/// A divisor with more digits than exact arithmetic takes on.
#[cfg(feature = "arbitrary-precision")]
pub(crate) struct MultipleOfDecimalValidator {
    multiple_of: numeric::bignum::Decimal,
    original_value: serde_json::Number,
    location: Location,
}

#[cfg(feature = "arbitrary-precision")]
impl<F: Json> Validate<F> for MultipleOfDecimalValidator {
    fn is_valid(&self, instance: &F::Node<'_>, _ctx: &mut ValidationContext) -> bool {
        instance.as_number().is_none_or(|item| {
            numeric::bignum::Decimal::parse(&item.as_str()).is_multiple_of(&self.multiple_of)
        })
    }

    fn validate<'i>(
        &self,
        instance: &F::Node<'i>,
        location: &LazyLocation,
        tracker: Option<&RefTracker>,
        ctx: &mut ValidationContext,
    ) -> Result<(), ValidationError<'i>> {
        if !Validate::<F>::is_valid(self, instance, ctx) {
            return Err(ValidationError::multiple_of(
                self.location.clone(),
                crate::paths::capture_evaluation_path(tracker, &self.location),
                location.into(),
                instance.lazy_value(),
                Value::Number(self.original_value.clone()),
            ));
        }
        Ok(())
    }
}

#[inline]
pub(crate) fn compile<'a, F: Json>(
    ctx: &compiler::Context<F>,
    _: &'a Map<String, Value>,
    schema: &'a Value,
) -> Option<CompilationResult<'a, F>> {
    if let Value::Number(multiple_of) = schema {
        let location = ctx.location().join("multipleOf");
        // Metaschema validation normally checks this first. Keep the local compiler
        // safe when compiling a metaschema or running without that validation.
        if !positive(multiple_of) {
            let error = ValidationError::schema("multipleOf must be greater than zero")
                .with_schema_context(schema, location, "multipleOf");
            return Some(Err(error));
        }

        #[cfg(feature = "arbitrary-precision")]
        {
            if let Some(decimal) = numeric::bignum::past_digit_budget(multiple_of.as_str()) {
                return Some(Ok(Box::new(MultipleOfDecimalValidator {
                    multiple_of: decimal,
                    original_value: multiple_of.clone(),
                    location,
                })));
            }
            // Try BigInt first for large integers
            if let Some(bigint_multiple) = numeric::bignum::try_parse_bigint(multiple_of) {
                return Some(MultipleOfBigIntValidator::compile(
                    bigint_multiple,
                    multiple_of,
                    location,
                ));
            }
            // Then try BigFraction for exact decimal precision
            if let Some(bigfrac_multiple) = numeric::bignum::try_parse_bigfraction(multiple_of) {
                return Some(MultipleOfBigFracValidator::compile(
                    bigfrac_multiple,
                    multiple_of,
                    location,
                ));
            }
        }

        if let Some(divisor) = multiple_of.as_u64().and_then(NonZeroU64::new) {
            return Some(MultipleOfIntegerValidator::compile(
                IntegralDivisor::Uint(divisor),
                multiple_of,
                location,
            ));
        }
        if let Some(f64_value) = checked_float_bound(multiple_of) {
            if f64_value.fract() == 0.0 {
                Some(MultipleOfIntegerValidator::compile(
                    IntegralDivisor::Float(f64_value),
                    multiple_of,
                    location,
                ))
            } else {
                Some(MultipleOfFloatValidator::compile(
                    f64_value,
                    #[cfg(feature = "arbitrary-precision")]
                    multiple_of,
                    location,
                ))
            }
        } else {
            Some(number_range_error(ctx, "multipleOf", schema))
        }
    } else {
        let location = ctx.location().join("multipleOf");
        Some(Err(ValidationError::single_type_error(
            location.clone(),
            location,
            Location::new(),
            LazyInstance::Ready(Cow::Borrowed(schema)),
            JsonType::Number,
        )))
    }
}

fn positive(number: &serde_json::Number) -> bool {
    if let Some(value) = number.as_f64() {
        if value != 0.0 {
            return value > 0.0;
        }
    }
    // Overflow and underflow do not make a positive preserved literal invalid.
    let text = JsonNumber::as_str(number);
    !text.starts_with('-')
        && text
            .split(['e', 'E'])
            .next()
            .is_some_and(|significand| significand.bytes().any(|byte| matches!(byte, b'1'..=b'9')))
}

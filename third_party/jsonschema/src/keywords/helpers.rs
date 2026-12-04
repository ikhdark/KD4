#![allow(clippy::float_cmp, clippy::cast_sign_loss)]

use crate::LazyInstance;
use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::{compiler, paths::Location, types::JsonType, Json, ValidationError};

/// A non-negative bound on a collection size, saturating at `u64::MAX`.
///
/// Sizes are `usize`-bounded, so a bound at or past `u64::MAX` rules out nothing that `u64::MAX`
/// already allows: `max*` still accepts every instance that can exist, `min*` still rejects every
/// one. Saturating keeps the runtime check a plain `u64` compare rather than a bignum.
///
/// `None` for anything that is not a non-negative integer under this draft; the caller turns that
/// into a compilation error.
pub(crate) fn size_limit<F: Json>(ctx: &compiler::Context<F>, schema: &Value) -> Option<u64> {
    let (negative, magnitude) =
        integer_bound(schema.as_number()?, ctx.supports_integer_valued_numbers())?;
    (!negative).then_some(magnitude)
}

#[cfg(feature = "arbitrary-precision")]
fn integer_bound(number: &serde_json::Number, integer_valued: bool) -> Option<(bool, u64)> {
    if let Some(value) = number.as_u64() {
        return Some((false, value));
    }
    let text = number.as_str();
    if !integer_valued && text.contains(['.', 'e', 'E']) {
        return None;
    }
    decimal_integer_magnitude(text)
}

// The input is the text of a JSON number. Classify it before converting its
// magnitude: the exponent may be too large even for floating point, and
// rounding a fractional or negative value to zero cannot make it a bound.
#[cfg(feature = "arbitrary-precision")]
pub(crate) fn decimal_integer_magnitude(text: &str) -> Option<(bool, u64)> {
    let negative = text.starts_with('-');
    let text = text.strip_prefix('-').unwrap_or(text);
    let (coefficient, exponent) = text.split_once(['e', 'E']).unwrap_or((text, ""));
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    let digits = || whole.bytes().chain(fraction.bytes());
    let leading_zeros = digits().take_while(|&digit| digit == b'0').count();
    let digits_len = whole.len() + fraction.len();
    if leading_zeros == digits_len {
        return Some((false, 0));
    }
    let trailing_zeros = fraction
        .bytes()
        .rev()
        .chain(whole.bytes().rev())
        .take_while(|&digit| digit == b'0')
        .count();
    // An exponent that exceeds i128 cannot be offset by a fraction length
    // bounded by usize; saturating here still gives the exact classification.
    let exponent_is_negative = exponent.starts_with('-');
    let exponent = exponent
        .trim_start_matches(['+', '-'])
        .bytes()
        .fold(0_i128, |current, digit| {
            current.saturating_mul(10).saturating_add(i128::from(digit - b'0'))
        });
    let exponent = if exponent_is_negative { -exponent } else { exponent };
    let zeros = exponent.saturating_add(trailing_zeros as i128 - fraction.len() as i128);
    if zeros < 0 {
        return None;
    }
    let significant_len = digits_len - leading_zeros - trailing_zeros;
    if zeros > 20 || significant_len as i128 + zeros > 20 {
        return Some((negative, u64::MAX));
    }
    let magnitude = digits()
        .skip(leading_zeros)
        .take(significant_len)
        .chain(std::iter::repeat_n(b'0', zeros as usize))
        .fold(0_u64, |current, digit| {
            current.saturating_mul(10).saturating_add(u64::from(digit - b'0'))
        });
    Some((negative, magnitude))
}

#[cfg(not(feature = "arbitrary-precision"))]
fn integer_bound(number: &serde_json::Number, integer_valued: bool) -> Option<(bool, u64)> {
    use jsonschema_value::JsonNumber;

    if let Some(value) = number.as_u64() {
        return Some((false, value));
    }
    if let Some(value) = number.as_i64() {
        return Some((value < 0, value.unsigned_abs()));
    }
    // Without the original token, large bare integers and scientific notation
    // can become indistinguishable. Apply the same policy as Draft 4's type
    // keyword rather than applying a separate cutoff just for collection bounds.
    if !integer_valued && !number.is_written_as_integer() {
        return None;
    }
    let value = number.as_f64()?;
    #[allow(clippy::cast_possible_truncation)]
    (value.trunc() == value).then_some((value < 0.0, value.abs() as u64))
}

/// Extract a u64 value from a schema map, returning a compilation error if invalid.
///
/// This is a defensive check - normally caught by metaschema validation.
#[inline]
pub(crate) fn map_get_u64<'a, F: Json>(
    m: &'a Map<String, Value>,
    ctx: &compiler::Context<F>,
    keyword: &str,
) -> Option<Result<u64, ValidationError<'a>>> {
    let schema_value = m.get(keyword)?;
    Some(match size_limit(ctx, schema_value) {
        Some(limit) => Ok(limit),
        None => Err(fail_on_non_positive_integer(
            schema_value,
            ctx.location().join(keyword),
            ctx.supports_integer_valued_numbers(),
        )),
    })
}

/// Create a compilation error for schema values that must be non-negative integers.
///
/// This is a defensive check - normally caught by metaschema validation.
pub(crate) fn fail_on_non_positive_integer(
    schema_value: &Value,
    schema_path: Location,
    integer_valued: bool,
) -> ValidationError<'_> {
    if schema_value
        .as_number()
        .and_then(|number| integer_bound(number, integer_valued))
        .is_some_and(|(negative, _)| negative)
    {
        // Negative integer
        ValidationError::minimum(
            schema_path.clone(),
            schema_path,
            Location::new(),
            LazyInstance::Ready(Cow::Borrowed(schema_value)),
            0.into(),
        )
    } else {
        // Wrong type (string, object, etc.)
        ValidationError::single_type_error(
            schema_path.clone(),
            schema_path,
            Location::new(),
            LazyInstance::Ready(Cow::Borrowed(schema_value)),
            JsonType::Integer,
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::tests_util;
    use serde_json::{json, Value};
    use test_case::test_case;

    #[cfg(feature = "arbitrary-precision")]
    #[test]
    fn decimal_integer_bounds_are_exact_before_saturating() {
        use super::decimal_integer_magnitude as parse;
        assert_eq!(parse("1e1000"), Some((false, u64::MAX)));
        assert_eq!(parse(&format!("1{}", "0".repeat(1000))), Some((false, u64::MAX)));
        assert_eq!(parse("9007199254740993.0"), Some((false, 9007199254740993)));
        assert_eq!(parse("18446744073709551614"), Some((false, u64::MAX - 1)));
        assert_eq!(parse("1.0000000000000000001"), None);
        assert_eq!(parse("1e-1000"), None);
        assert_eq!(parse("-1e-1000"), None);
        assert_eq!(parse("-0e-9999999999999999999999999999999999999999"), Some((false, 0)));
        assert_eq!(parse("120000e-4"), Some((false, 12)));
        assert_eq!(parse("-120.000e-1"), Some((true, 12)));
    }

    #[cfg(feature = "arbitrary-precision")]
    #[test]
    fn collection_keywords_apply_huge_exponent_bounds() {
        let schema: Value = serde_json::from_str(r#"{"maxItems": 1e1000}"#).unwrap();
        let validator = crate::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&json!([1, 2])));
        assert!(validator.validate(&json!([])).is_ok());

        let schema: Value = serde_json::from_str(r#"{"minItems": 1e1000}"#).unwrap();
        let validator = crate::validator_for(&schema).unwrap();
        assert!(!validator.is_valid(&json!([1, 2])));
        assert!(validator.validate(&json!([])).is_err());
    }


    #[test_case(&json!({"maxItems": -1}), "-1 is less than the minimum of 0", "/maxItems"; "max items negative")]
    #[test_case(&json!({"maxItems": "a"}), "\"a\" is not of type \"integer\"", "/maxItems"; "max items not integer")]
    #[test_case(&json!({"minItems": -1}), "-1 is less than the minimum of 0", "/minItems"; "min items negative")]
    #[test_case(&json!({"maxLength": -1}), "-1 is less than the minimum of 0", "/maxLength"; "max length negative")]
    #[test_case(&json!({"minLength": "a"}), "\"a\" is not of type \"integer\"", "/minLength"; "min length not integer")]
    #[test_case(&json!({"maxProperties": -1}), "-1 is less than the minimum of 0", "/maxProperties"; "max properties negative")]
    #[test_case(&json!({"minProperties": 1.5}), "1.5 is not of type \"integer\"", "/minProperties"; "min properties fractional")]
    #[test_case(&json!({"contains": {}, "minContains": -1}), "-1 is less than the minimum of 0", "/minContains"; "min contains negative")]
    #[test_case(&json!({"contains": {}, "maxContains": "a"}), "\"a\" is not of type \"integer\"", "/maxContains"; "max contains not integer")]
    fn malformed_size_limit(schema: &Value, message: &str, location: &str) {
        tests_util::assert_compile_error(schema, message, location);
    }
}

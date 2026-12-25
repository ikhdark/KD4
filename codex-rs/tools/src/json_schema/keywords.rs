//! Owns which assertion keywords the tool schema subset supports.

use serde_json::Number;

pub(super) const UNSUPPORTED_ASSERTION_KEYS: &[&str] = &[
    "not",
    "if",
    "then",
    "else",
    "prefixItems",
    "additionalItems",
    "contains",
    "minContains",
    "maxContains",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "dependencies",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedItems",
    "unevaluatedProperties",
    "$dynamicRef",
    "$recursiveRef",
    "$dynamicAnchor",
    "$recursiveAnchor",
];

pub(super) const CARDINALITY_KEYS: [&str; 4] = ["minLength", "maxLength", "minItems", "maxItems"];

pub(super) fn exact_u64_cardinality(number: &Number) -> Option<u64> {
    if let Some(value) = number.as_u64() {
        return Some(value);
    }
    // Keep the decimal spelling (serde_json arbitrary_precision). A float
    // conversion could round a fraction up to an integer, narrowing the schema.
    let text = number.to_string();
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((&text, "0"));
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{integer}{fraction}");
    let significant = digits.trim_matches('0');
    if significant.is_empty() {
        return Some(0);
    }
    if negative {
        return None;
    }
    let trailing = i64::try_from(digits.len() - digits.trim_end_matches('0').len()).ok()?;
    let fractional = i64::try_from(fraction.len()).ok()?;
    let zeroes = exponent.parse::<i64>().ok()?.checked_add(trailing)?.checked_sub(fractional)?;
    let zeroes = u32::try_from(zeroes).ok()?;
    significant.parse::<u64>().ok()?.checked_mul(10_u64.checked_pow(zeroes)?)
}

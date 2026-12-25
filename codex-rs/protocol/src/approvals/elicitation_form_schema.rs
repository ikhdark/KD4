//! Rejects elicitation forms that no answer can satisfy.

use std::cmp::Ordering;
use std::collections::HashSet;

use serde_json::Value as JsonValue;

/// Check invariants that plain decoding of the restricted MCP form dialect
/// cannot express. Callers still decode the schema's types and omit absent
/// optional keywords; this does not validate arbitrary `openai/form` schemas.
pub fn validate_mcp_elicitation_form_schema(schema: &JsonValue) -> Result<(), String> {
    crate::schema_validation::check_input_schema(schema).map_err(|error| error.to_string())?;
    let properties = schema
        .get("properties")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "MCP form schema must have an object of properties".to_string())?;

    let mut required_names = HashSet::new();
    if let Some(required) = schema.get("required").and_then(JsonValue::as_array) {
        required_names.reserve(required.len());
        for name in required {
            let name = name
                .as_str()
                .ok_or_else(|| "MCP form required property names must be strings".to_string())?;
            if !required_names.insert(name) {
                return Err(format!("MCP form repeats required property {name:?}"));
            }
            if !properties.contains_key(name) {
                return Err(format!("MCP form does not define required property {name:?}"));
            }
        }
    }

    for (name, property) in properties {
        let invalid = |reason| format!("MCP form property {name:?}: {reason}");
        validate_mcp_elicitation_choices(property).map_err(invalid)?;
        let items = property.get("items");
        if let Some(items) = items {
            validate_mcp_elicitation_choices(items).map_err(invalid)?;
        }
        // An optional field can be omitted even when no value satisfies it.
        if !required_names.contains(name.as_str()) {
            continue;
        }
        let field_type = property.get("type").and_then(JsonValue::as_str);
        let bounds = match field_type {
            Some("string") => ("minLength", "maxLength"),
            Some("array") => ("minItems", "maxItems"),
            Some("number" | "integer") => ("minimum", "maximum"),
            _ => continue,
        };
        if let (Some(min), Some(max)) = (
            property.get(bounds.0).and_then(JsonValue::as_number),
            property.get(bounds.1).and_then(JsonValue::as_number),
        ) {
            let min = ElicitationDecimal::parse(min).map_err(invalid)?;
            let max = ElicitationDecimal::parse(max).map_err(invalid)?;
            if min.cmp(&max).is_gt() {
                return Err(format!(
                    "MCP form property {name:?}: {} exceeds {}",
                    bounds.0, bounds.1
                ));
            }
            if field_type == Some("integer") && min.shares_open_integer_interval(&max) {
                return Err(invalid("minimum and maximum leave no valid integer"));
            }
        }
        if let Some(items) = items {
            if property
                .get("minItems")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0)
                > 0
                && items
                    .get("enum")
                    .and_then(JsonValue::as_array)
                    .is_some_and(Vec::is_empty)
            {
                return Err(invalid("minItems is positive but no choices are defined"));
            }
        } else if property
            .get("enum")
            .and_then(JsonValue::as_array)
            .is_some_and(Vec::is_empty)
        {
            return Err(invalid("enum must contain at least one choice"));
        }
    }
    Ok(())
}

/// A JSON number viewed as sign, decimal point position, and significant digits.
/// Comparing the retained digits avoids rounding mixed bounds through `f64`.
struct ElicitationDecimal<'a> {
    sign: i8,
    point: i128,
    significant: &'a str,
}

impl<'a> ElicitationDecimal<'a> {
    fn parse(number: &'a serde_json::Number) -> Result<Self, &'static str> {
        let text = number.as_str();
        let (sign, text) = text.strip_prefix('-').map_or((1, text), |text| (-1, text));
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
        let Some(first) = mantissa.find(|digit| matches!(digit, '1'..='9')) else {
            return Ok(Self {
                sign: 0,
                point: 0,
                significant: "",
            });
        };
        let dot = mantissa.find('.').unwrap_or(mantissa.len());
        // When significance starts after the dot, don't count the dot as a digit.
        let shift = dot as i128 - first as i128 + i128::from(first > dot);
        let point = exponent
            .parse::<i128>()
            .ok()
            .and_then(|exponent| exponent.checked_add(shift))
            .ok_or("numeric bound exponent is out of range")?;
        let significant = mantissa[first..].trim_end_matches(['0', '.']);
        Ok(Self {
            sign,
            point,
            significant,
        })
    }

    fn digits(&self) -> impl Iterator<Item = u8> + '_ {
        self.significant.bytes().filter(|digit| *digit != b'.')
    }

    fn cmp(&self, other: &Self) -> Ordering {
        self.sign.cmp(&other.sign).then_with(|| {
            let magnitude = self
                .point
                .cmp(&other.point)
                .then_with(|| self.digits().cmp(other.digits()));
            if self.sign < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
    }

    fn has_fraction(&self) -> bool {
        let digits = self.significant.len() - usize::from(self.significant.contains('.'));
        self.sign != 0 && self.point < digits as i128
    }

    /// Two ordered fractional bounds exclude every integer exactly when they
    /// have the same sign and the same integer part.
    fn shares_open_integer_interval(&self, other: &Self) -> bool {
        self.sign == other.sign
            && self.has_fraction()
            && other.has_fraction()
            && ((self.point <= 0 && other.point <= 0)
                || (self.point == other.point
                    && self.point > 0
                    && self
                        .digits()
                        .take(self.point as usize)
                        .eq(other.digits().take(self.point as usize))))
    }
}

fn validate_mcp_elicitation_choices(schema: &JsonValue) -> Result<(), &'static str> {
    if let Some(options) = schema.get("oneOf").and_then(JsonValue::as_array) {
        if options.is_empty() {
            return Err("oneOf must contain at least one choice");
        }
        let mut constants = HashSet::with_capacity(options.len());
        for option in options {
            if let Some(constant) = option.get("const").and_then(JsonValue::as_str)
                && !constants.insert(constant)
            {
                return Err("oneOf choices must have distinct constants");
            }
        }
    }
    if schema
        .get("anyOf")
        .and_then(JsonValue::as_array)
        .is_some_and(Vec::is_empty)
    {
        return Err("anyOf must contain at least one choice");
    }
    Ok(())
}

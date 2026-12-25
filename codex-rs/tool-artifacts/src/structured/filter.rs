//! Owns the comparison of one row field with a filter operand.

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    Exists,
    Missing,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    pub pointer: String,
    pub op: Operator,
    // Keep explicit null distinct from an omitted comparison operand.
    #[serde(
        default,
        deserialize_with = "operand",
        skip_serializing_if = "Option::is_none"
    )]
    pub value: Option<Value>,
}

impl Filter {
    pub(crate) fn has_valid_operand(&self) -> bool {
        matches!(self.op, Operator::Exists | Operator::Missing) == self.value.is_none()
    }
}

fn operand<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

pub(crate) fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && !pointer
            .split('~')
            .skip(1)
            .any(|part| !part.starts_with(['0', '1']))
}

const MAX_OPERAND_BYTES: usize = 4096;
const MAX_EXPONENT: i64 = 4096;

fn decimal(number: &serde_json::Number) -> Result<bigdecimal::BigDecimal, String> {
    let text = number.to_string();
    // Bound both parsing and scale alignment during comparison. Oversized
    // operands are selector errors, never silently treated as non-matching.
    if text.len() > MAX_OPERAND_BYTES {
        return Err(format!("numeric ordering operand exceeds {MAX_OPERAND_BYTES} bytes"));
    }
    let exponent = text.split(['e', 'E']).nth(1)
        .map(str::parse::<i64>).transpose()
        .map_err(|_| "numeric ordering exponent out of range")?.unwrap_or(0);
    if !(-MAX_EXPONENT..=MAX_EXPONENT).contains(&exponent) {
        return Err(format!("numeric ordering exponent exceeds +/-{MAX_EXPONENT}"));
    }
    text.parse().map_err(|error| format!("invalid numeric ordering operand: {error}"))
}

fn compare(left: &Value, right: &Value) -> Result<Option<std::cmp::Ordering>, String> {
    Ok(match (left, right) {
        (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
        (Value::Number(left), Value::Number(right)) => {
            let integer = |number: &serde_json::Number| {
                number
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| number.as_u64().map(i128::from))
            };
            if let (Some(left), Some(right)) = (integer(left), integer(right)) {
                Some(left.cmp(&right))
            } else {
                Some(decimal(left)?.cmp(&decimal(right)?))
            }
        }
        _ => None,
    })
}

pub(crate) fn matches(row: &Value, filter: &Filter) -> Result<bool, String> {
    let field = row.pointer(&filter.pointer);
    Ok(match filter.op {
        Operator::Exists => field.is_some(),
        Operator::Missing => field.is_none(),
        // Equality and contains compare JSON representations (for example,
        // 1 and 1.0 need not be equal). Relational operators instead order
        // numeric values by magnitude. Preserve existing filter compatibility.
        Operator::Eq => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| a == b),
        Operator::Ne => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| a != b),
        Operator::Contains => field
            .zip(filter.value.as_ref())
            .is_some_and(|(a, b)| match (a, b) {
                (Value::String(a), Value::String(b)) => a.contains(b),
                (Value::Array(a), b) => a.contains(b),
                _ => false,
            }),
        op => field
            .zip(filter.value.as_ref())
            .map(|(a, b)| compare(a, b)).transpose()?.flatten()
            .is_some_and(|order| match op {
                Operator::Lt => order.is_lt(),
                Operator::Le => order.is_le(),
                Operator::Gt => order.is_gt(),
                Operator::Ge => order.is_ge(),
                _ => false,
            }),
    })
}

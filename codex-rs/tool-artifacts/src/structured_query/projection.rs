//! Owns the scalar projections a query can select.

use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::Result;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Expression {
    Pointer(String),
    Derived {
        op: Scalar,
        pointer: String,
        other: Option<String>,
        n: Option<usize>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scalar {
    ByteLen,
    CharLen,
    LineCount,
    Sha256,
    Prefix,
    NumSub,
    Coalesce,
}

pub(super) fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).filter(|x| x.is_finite())
}

pub(super) fn project(expr: &Expression, row: &Value) -> Result<Value> {
    let get = |p: &str| row.pointer(p).unwrap_or(&Value::Null);
    let Expression::Derived {
        op,
        pointer,
        other,
        n,
    } = expr
    else {
        let Expression::Pointer(p) = expr else {
            unreachable!()
        };
        return Ok(get(p).clone());
    };
    let v = get(pointer);
    let s = v.as_str();
    let b = other.as_deref().map(get);
    Ok(match op {
        Scalar::ByteLen => json!(s.map(str::len)),
        Scalar::CharLen => json!(s.map(|s| s.chars().count())),
        Scalar::LineCount => json!(s.map(|s| s.lines().count())),
        Scalar::Sha256 => json!(s.map(|s| hex::encode(Sha256::digest(s)))),
        Scalar::Prefix => json!(s.map(|s| s.chars().take(n.unwrap_or(160)).collect::<String>())),
        Scalar::NumSub => json!(
            finite_number(v)
                .zip(b.and_then(finite_number))
                .map(|(a, b)| a - b)
                .filter(|x| x.is_finite())
        ),
        Scalar::Coalesce => {
            if v.is_null() {
                b.cloned().unwrap_or_default()
            } else {
                v.clone()
            }
        }
    })
}

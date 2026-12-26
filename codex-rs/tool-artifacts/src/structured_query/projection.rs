//! Owns the scalar projections a query can select.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

use super::Fields;
use super::Result;

const MAX_SCALAR_BYTES: usize = 8192;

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

fn alias_returned_container(alias: &str, first: impl std::fmt::Display) -> String {
    format!(
        "select alias {alias} at line {first} returned a container. \
         Use a scalar pointer only when that scalar is the required result. \
         For the complete container recover the exact original record and apply the original selection."
    )
}

fn alias_too_large(alias: &str, first: impl std::fmt::Display, bytes: usize) -> String {
    format!(
        "select alias {alias} at line {first} returned {bytes} UTF-8 bytes (maximum {MAX_SCALAR_BYTES}). \
         For a requested preview use {{op:'prefix',pointer,n:160}}; for a requested size use {{op:'byte_len',pointer}}. \
         For the full value recover the exact original record and apply the original expression."
    )
}

pub(super) fn project_fields(
    select: &BTreeMap<String, Expression>,
    row: &Value,
    first: usize,
) -> Result<Fields> {
    let mut fields = Fields::new();
    for (alias, expr) in select {
        let v = project(expr, row)?;
        if v.is_object() || v.is_array() {
            return Err(alias_returned_container(alias, first));
        }
        if let Some(s) = v.as_str()
            && s.len() > MAX_SCALAR_BYTES
        {
            return Err(alias_too_large(alias, first, s.len()));
        }
        fields.insert(alias.clone(), v);
    }
    Ok(fields)
}

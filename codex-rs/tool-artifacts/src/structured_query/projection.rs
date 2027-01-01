//! Owns the scalar projections a query can select.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::json;

use super::Fields;
use super::Result;

const MAX_SCALAR_BYTES: usize = 8192;

#[derive(Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Expression {
    Pointer(String),
    Derived {
        op: Scalar,
        pointer: String,
        n: Option<usize>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scalar {
    ByteLen,
    Prefix,
}

pub(super) fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).filter(|x| x.is_finite())
}

fn project(expr: &Expression, row: &Value) -> Value {
    let get = |p: &str| row.pointer(p).unwrap_or(&Value::Null);
    let (op, pointer, n) = match expr {
        Expression::Pointer(pointer) => return get(pointer).clone(),
        Expression::Derived { op, pointer, n } => (op, pointer, n),
    };
    let s = get(pointer).as_str();
    match op {
        Scalar::ByteLen => json!(s.map(str::len)),
        Scalar::Prefix => json!(s.map(|s| s.chars().take(n.unwrap_or(160)).collect::<String>())),
    }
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
        let v = project(expr, row);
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

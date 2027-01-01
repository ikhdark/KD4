//! Owns the scalar projections a query can select.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::json;

use super::Fields;
use super::Result;

const MAX_SCALAR_BYTES: usize = 8192;
/// A longer value is shown by its start.
const PREVIEW_BYTES: usize = 1024;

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

/// Groups and scores compare values, so that a preview would change the result.
fn needs_exact_scalar(alias: &str, first: impl std::fmt::Display) -> String {
    format!(
        "select alias {alias} at line {first} is a container or longer than {MAX_SCALAR_BYTES} bytes. \
         group_by and top_k.field take shorter scalars, for example {{op:'prefix',pointer,n:160}} or {{op:'byte_len',pointer}}."
    )
}

fn preview(text: &str) -> Value {
    json!({"preview": text[..text.floor_char_boundary(PREVIEW_BYTES)], "bytes": text.len(), "truncated": true})
}

/// `exact` names the aliases whose values are compared.
pub(super) fn project_fields(
    select: &BTreeMap<String, Expression>,
    row: &Value,
    first: usize,
    exact: &[&str],
) -> Result<Fields> {
    let mut fields = Fields::new();
    for (alias, expr) in select {
        let mut v = project(expr, row);
        let container = v.is_object() || v.is_array();
        let long = match &v {
            Value::String(text) => (text.len() > MAX_SCALAR_BYTES).then(|| preview(text)),
            _ if container => {
                let text = v.to_string();
                (text.len() > MAX_SCALAR_BYTES).then(|| preview(&text))
            }
            _ => None,
        };
        if (container || long.is_some()) && exact.contains(&alias.as_str()) {
            return Err(needs_exact_scalar(alias, first));
        }
        if let Some(preview) = long {
            v = preview;
        }
        fields.insert(alias.clone(), v);
    }
    Ok(fields)
}

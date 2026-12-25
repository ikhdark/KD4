//! Owns the next step offered after a failed cell.

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NestedEffects {
    None,
    Possible,
}

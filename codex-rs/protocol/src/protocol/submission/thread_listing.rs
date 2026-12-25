//! Defines how thread listings are sorted or filtered.

use serde::Deserialize;
use serde::Serialize;

use crate::ThreadId;

/// The timestamp used to order thread listings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadSortKey {
    #[default]
    #[serde(rename = "CreatedAt")]
    CreatedAt,
    #[serde(rename = "UpdatedAt")]
    UpdatedAt,
    #[serde(rename = "RecencyAt")]
    RecencyAt,
}

/// The direction used to order thread listings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortDirection {
    #[serde(rename = "Asc")]
    Asc,
    #[default]
    #[serde(rename = "Desc")]
    Desc,
}

/// Spawn-graph relationship used to filter thread listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThreadRelationFilter {
    #[serde(rename = "DirectChildrenOf")]
    DirectChildrenOf(ThreadId),
    #[serde(rename = "DescendantsOf")]
    DescendantsOf(ThreadId),
}

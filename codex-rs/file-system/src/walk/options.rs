//! Owns the options that bound a filesystem walk.

use crate::walk::filters::WalkFilters;

/// Bounds for a recursive filesystem walk.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkOptions {
    /// Maximum directory depth below the root that may be traversed.
    pub max_depth: usize,
    /// Maximum number of directories that may be traversed, including the root.
    pub max_directories: usize,
    /// Maximum number of directory entries that may be examined. With include
    /// filters it instead bounds the matching files returned; examined entries
    /// then remain bounded by the walk's hard maximum.
    pub max_entries: usize,
    /// Whether directory symlinks should be followed; omitted by older clients.
    #[serde(default)]
    pub follow_directory_symlinks: bool,
    /// Aggregate during traversal instead of retaining individual entry paths.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub summary_only: bool,
    /// Retain cheap entry metadata from enumeration; default false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_metadata: bool,
    /// Whether directories whose names start with `.` should be returned but not traversed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prune_hidden_directories: bool,
    /// Apply ancestor and nested `.gitignore` files inside Git repositories only,
    /// independently of hidden traversal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub apply_gitignore: bool,
    #[serde(default, skip_serializing_if = "WalkFilters::is_empty")]
    pub filters: WalkFilters,
}

//! Edits of the user's config.toml: one locked transaction, one table layout, one file per kind of edit.

pub(super) mod builder;
mod document;
mod layout;
mod locked_file;
pub(super) mod marketplace;
pub(super) mod mcp;
pub(super) mod plugin;
mod project_trust;

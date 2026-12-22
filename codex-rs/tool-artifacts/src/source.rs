//! Source decoding, structural selection and revision-bound byte acquisition.
pub mod code_sections;
pub mod encoding;
pub mod ranges;
mod markdown_sections;
mod toml_sections;
mod structural_metrics;
pub mod structure;
pub mod snapshot;

// A freshness check is not a selector delivery outcome.
pub const UNCHANGED_SELECTION_STATUS: &str = "unchanged";

pub use codex_protocol::artifact::ReadMode;

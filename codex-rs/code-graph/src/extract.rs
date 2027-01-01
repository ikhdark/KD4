//! Chooses the extractor of a source file and runs it under a deadline.

use std::time::Instant;

use codex_tool_artifacts::source::code_sections::SourceKind;
use codex_tool_artifacts::source::code_sections::parse_source;
use codex_tool_artifacts::source::code_sections::source_kind;

use crate::facts::FactsBuilder;
use crate::facts::FileFacts;

mod javascript;
mod powershell;
mod python;
mod rust;
mod tree;

/// `None` when the language is not supported or the deadline passed.
pub fn extract(path: &str, source: &str, deadline: Instant) -> Option<FileFacts> {
    let language = source_kind(path)?;
    let tree = parse_source(path, source, deadline)?;
    let mut builder = FactsBuilder::default();
    let root = tree.root_node();
    match language {
        SourceKind::Rust => rust::extract(root, source, &mut builder),
        SourceKind::Python => python::extract(root, source, &mut builder),
        SourceKind::PowerShell => powershell::extract(root, source, &mut builder),
        SourceKind::JavaScript | SourceKind::TypeScript | SourceKind::Tsx => {
            javascript::extract(root, source, &mut builder);
        }
    }
    Some(builder.finish(&tree, source))
}

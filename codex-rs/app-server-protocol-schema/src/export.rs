//! Writes the TypeScript and JSON trees of the app-server protocol into a fresh folder.

mod experimental_methods;
mod json_schema;
mod json_tree;
mod schema_bundle;
mod typescript;
mod typescript_stage;

use anyhow::Context;
use anyhow::Result;
use std::fs;
use std::path::Path;
pub(crate) use json_schema::GeneratedSchema;
use experimental_methods::experimental_method_types;
use json_schema::pretty_json_value_bytes;
use json_tree::generate_json_schema_values;
pub(crate) use typescript_stage::write_ts_tree;

pub(crate) fn write_json_tree(out_dir: &Path) -> Result<()> {
    for (relative_path, value) in generate_json_schema_values()? {
        let path = out_dir.join(relative_path);
        if let Some(parent) = path.parent() {
            ensure_dir(parent)?;
        }
        fs::write(&path, pretty_json_value_bytes(value)?)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Failed to create output directory {}", dir.display()))
}

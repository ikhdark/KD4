//! Owns the command that regenerates the checked-in app-server schema folder.

use anyhow::Context;
use anyhow::Result;
use std::path::Path;

/// The schema folder in this repository; the Python SDK generator reads it there.
const CHECKED_IN_SCHEMA_ROOT: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../app-server-protocol/schema");

fn main() -> Result<()> {
    codex_app_server_protocol_schema::write_schema_fixtures(Path::new(CHECKED_IN_SCHEMA_ROOT))
        .with_context(|| {
            format!("failed to regenerate schema fixtures under {CHECKED_IN_SCHEMA_ROOT}")
        })
}

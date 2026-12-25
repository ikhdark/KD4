//! Owns the command that regenerates the checked-in app-server schema folder.

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

/// The schema folder in this repository; the Python SDK generator reads it there.
const CHECKED_IN_SCHEMA_ROOT: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../app-server-protocol/schema");

#[derive(Parser, Debug)]
#[command(
    about = "Regenerate vendored app-server schema fixtures",
    long_about = "Generate both fixture trees, then replace the local typescript/ and json/ subtrees. If replacement fails, recovery data is retained. This command does not install or publish Codex."
)]
struct Args {
    /// Root directory containing `typescript/` and `json/`.
    #[arg(long = "schema-root", value_name = "DIR")]
    schema_root: Option<PathBuf>,

    /// Optional path to the Prettier executable to format generated TypeScript files.
    #[arg(short = 'p', long = "prettier", value_name = "PRETTIER_BIN")]
    prettier: Option<PathBuf>,

    /// Include experimental API methods and fields in generated fixtures.
    #[arg(long = "experimental")]
    experimental: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let schema_root = args
        .schema_root
        .unwrap_or_else(|| PathBuf::from(CHECKED_IN_SCHEMA_ROOT));

    codex_app_server_protocol_schema::write_schema_fixtures_with_options(
        &schema_root,
        args.prettier.as_deref(),
        codex_app_server_protocol_schema::SchemaFixtureOptions {
            experimental_api: args.experimental,
        },
    )
    .with_context(|| {
        format!(
            "failed to regenerate schema fixtures under {}",
            schema_root.display()
        )
    })
}

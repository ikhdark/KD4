use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

/// Generate or check the editor JSON Schema for `config.toml`.
#[derive(Parser)]
#[command(name = "codex-write-config-schema")]
struct Args {
    /// Check that the schema is current without modifying it.
    #[arg(long)]
    check: bool,
    #[arg(short, long, value_name = "PATH")]
    out: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let out_path = args
        .out
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config.schema.json"));
    if args.check {
        let current = std::fs::read(&out_path)
            .with_context(|| format!("failed to read config schema at {}", out_path.display()))?;
        let expected = codex_config::schema::config_schema_json()?;
        anyhow::ensure!(
            current == expected,
            "config schema at {} is out of date; regenerate it with codex-write-config-schema",
            out_path.display()
        );
    } else {
        codex_config::schema::write_config_schema(&out_path)?;
    }
    Ok(())
}

//! The public export commands and how they publish an output tree.

mod direct_output;
mod experimental_methods;
mod formatter;
mod json_schema;
mod json_tree;
mod schema_bundle;
mod typescript;
mod typescript_stage;

use direct_output::OutputAttempt;
use direct_output::with_output_attempt;
use direct_output::ensure_fresh_output_dir;
use json_schema::write_json_schema;
use typescript::ts_files_in_recursive;

use anyhow::Context;
use anyhow::Result;
use codex_protocol::protocol::RolloutLine;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
pub use json_tree::generate_json_schema_tree;
pub(crate) use json_schema::GeneratedSchema;
use experimental_methods::experimental_method_types;
use typescript_stage::finish_ts_export;
use typescript_stage::generate_ts_files;

#[derive(Clone, Copy, Debug)]
pub struct GenerateTsOptions {
    pub generate_indices: bool,
    pub ensure_headers: bool,
    /// Use the supplied executable with a 120-second total timeout, overridable
    /// by setting the positive integer CODEX_SCHEMA_PRETTIER_TIMEOUT_SECS.
    pub run_prettier: bool,
    pub experimental_api: bool,
}

impl Default for GenerateTsOptions {
    fn default() -> Self {
        Self {
            generate_indices: true,
            ensure_headers: true,
            run_prettier: true,
            experimental_api: false,
        }
    }
}

pub fn generate_ts_with_options(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    generate_ts_export(out_dir, prettier, options, false)
}

/// Export both formats as one attempt so a JSON failure cannot strand a
/// successful TypeScript pass in a caller's dedicated output directory.
pub fn generate_ts_and_json(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "json")?;
    generate_ts_export(out_dir, prettier, options, true)
}

fn generate_ts_export(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
    also_json: bool,
) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "ts")?;
    let staging = tempfile::Builder::new()
        .prefix("codex-schema-ts-")
        .tempdir()?;
    generate_ts_files(staging.path(), options)?;

    ensure_dir(out_dir)?;
    with_output_attempt(out_dir, |attempt| {
        let mut ts_files = Vec::new();
        for source in ts_files_in_recursive(staging.path())? {
            let relative_path = source.strip_prefix(staging.path())?;
            let destination = out_dir.join(relative_path);
            let mut input = fs::File::open(&source)
                .with_context(|| format!("Failed to open {}", source.display()))?;
            let mut output = attempt.create_file(relative_path)?;
            std::io::copy(&mut input, &mut output)
                .with_context(|| format!("Failed to write {}", destination.display()))?;
            ts_files.push(destination);
        }
        // Keep the exported v2 directory even when no types or index are emitted.
        attempt.ensure_subdir(Path::new("v2"))?;
        // Prettier must see the original destination paths for config/ignore
        // discovery and for custom executable arguments.
        finish_ts_export(&ts_files, prettier, options)?;
        if also_json {
            let tree = generate_json_schema_tree(options.experimental_api)?;
            write_json_tree(out_dir, attempt, tree)?;
        }
        Ok(())
    })
}

/// The fixture publisher owns this whole staging tree and can discard it if
/// generation fails; it does not need a second staging tree or per-file rollback.
pub(crate) fn generate_ts_in_fixture_stage(
    out_dir: &Path,
    prettier: Option<&Path>,
    options: GenerateTsOptions,
) -> Result<()> {
    generate_ts_files(out_dir, options)?;
    finish_ts_export(&ts_files_in_recursive(out_dir)?, prettier, options)
}

pub fn generate_internal_json_schema(out_dir: &Path) -> Result<()> {
    ensure_dir(out_dir)?;
    write_json_schema::<RolloutLine>(out_dir, "RolloutLine")?;
    Ok(())
}

pub fn generate_json_with_experimental(out_dir: &Path, experimental_api: bool) -> Result<()> {
    ensure_fresh_output_dir(out_dir, "json")?;
    let tree = generate_json_schema_tree(experimental_api)?;
    ensure_dir(out_dir)?;
    with_output_attempt(out_dir, |attempt| write_json_tree(out_dir, attempt, tree))
}

fn write_json_tree(
    out_dir: &Path,
    attempt: &mut OutputAttempt<'_>,
    tree: BTreeMap<PathBuf, Vec<u8>>,
) -> Result<()> {
    for (relative_path, bytes) in tree {
        let mut output = attempt.create_file(&relative_path)?;
        output.write_all(&bytes).with_context(|| {
            format!("Failed to write {}", out_dir.join(relative_path).display())
        })?;
    }
    Ok(())
}

fn output_dir_not_created(dir: &Path) -> String {
    format!("Failed to create output directory {}", dir.display())
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| output_dir_not_created(dir))
}

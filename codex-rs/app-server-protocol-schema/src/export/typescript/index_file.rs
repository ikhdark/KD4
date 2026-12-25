//! Owns the index files that re-export generated TypeScript types.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;

use super::GENERATED_TS_HEADER;

fn ts_files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in
        fs::read_dir(dir).with_context(|| format!("Failed to read dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension() == Some(OsStr::new("ts")) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Generate an index.ts file that re-exports all generated types.
/// Only the root index has a child v2 namespace to enumerate.
pub(in crate::export) fn generate_index_ts(out_dir: &Path, v2_out_dir: Option<&Path>) -> Result<PathBuf> {
    let files = ts_files_in(out_dir)?;
    let has_v2_ts = match v2_out_dir {
        Some(dir) => !ts_files_in(dir)?.is_empty(),
        None => false,
    };
    let mut content = generated_index_ts_with_header(index_ts_entries(
        &files.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
        has_v2_ts,
    ));

    if out_dir.join("serde_json/JsonValue.ts").is_file() {
        content.push_str("export type { JsonValue } from \"./serde_json/JsonValue\";\n");
    }
    let index_path = out_dir.join("index.ts");
    let mut f = fs::File::create(&index_path)
        .with_context(|| format!("Failed to create {}", index_path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write {}", index_path.display()))?;
    Ok(index_path)
}

fn generated_index_ts_with_header(content: String) -> String {
    let mut with_header = String::with_capacity(GENERATED_TS_HEADER.len() + content.len());
    with_header.push_str(GENERATED_TS_HEADER);
    with_header.push_str(&content);
    with_header
}

fn index_ts_entries(paths: &[&Path], has_v2_ts: bool) -> String {
    let mut stems: Vec<String> = paths
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("ts")))
        .filter_map(|path| {
            let stem = path.file_stem()?.to_string_lossy().into_owned();
            if stem == "index" { None } else { Some(stem) }
        })
        .filter(|stem| stem != "EventMsg")
        .collect();
    stems.sort();
    stems.dedup();

    let mut entries = String::new();
    for name in stems {
        let _ = writeln!(entries, "export type {{ {name} }} from \"./{name}\";");
    }
    if has_v2_ts {
        entries.push_str("export type * as v2 from \"./v2\";\n");
    }
    entries
}

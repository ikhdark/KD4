//! Owns which workspace paths are ordinary source files.

use std::path::Component;
use std::path::Path;

use super::credentials::names_credentials;

/// Only ordinary workspace source files, never a data dump, hidden directory,
/// alternate stream, or credential/configuration store. Other paths still get
/// the caller's existing fingerprint-only handling.
pub fn eligible_source(relative: &Path) -> bool {
    eligible_code(relative)
        || ordinary(relative)
            && matches!(
                extension(relative).as_str(),
                "html" | "css" | "scss" | "sql" | "md" | "mdx"
            )
}

/// Ordinary source that can run, unlike markup, styles and prose.
pub fn eligible_code(relative: &Path) -> bool {
    ordinary(relative)
        && matches!(
            extension(relative).as_str(),
            "rs" | "c"
                | "cc"
                | "cpp"
                | "cxx"
                | "h"
                | "hh"
                | "hpp"
                | "cs"
                | "fs"
                | "java"
                | "kt"
                | "kts"
                | "scala"
                | "swift"
                | "go"
                | "zig"
                | "dart"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "vue"
                | "svelte"
                | "py"
                | "rb"
                | "lua"
                | "php"
                | "ps1"
                | "psm1"
                | "sh"
                | "cmd"
                | "bat"
        )
}

fn extension(relative: &Path) -> String {
    let extension = relative.extension().and_then(|ext| ext.to_str());
    extension.unwrap_or_default().to_ascii_lowercase()
}

fn ordinary(relative: &Path) -> bool {
    relative.components().all(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        !name.starts_with('.')
            && !name.ends_with([' ', '.'])
            && !name.contains(':')
            && !names_credentials(name)
    })
}

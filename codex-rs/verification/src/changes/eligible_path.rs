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

/// Source, markup or configuration that a build can read, unlike prose and data.
pub fn eligible_build_input(relative: &Path) -> bool {
    eligible_code(relative)
        || ordinary(relative)
            && matches!(
                extension(relative).as_str(),
                "html"
                    | "css"
                    | "scss"
                    | "sql"
                    | "json"
                    | "jsonc"
                    | "toml"
                    | "yaml"
                    | "yml"
                    | "xml"
                    | "lock"
                    | "mod"
                    | "sum"
                    | "csproj"
                    | "fsproj"
                    | "vbproj"
                    | "sln"
                    | "slnx"
                    | "props"
                    | "targets"
                    | "gradle"
                    | "cmake"
                    | "mk"
                    | "cfg"
                    | "ini"
                    | "proto"
                    | "graphql"
            )
}

/// Whether a file is a program or a part of one, as far as its name tells. A script can have no
/// extension, and a page can hold one. Unlike the others this says nothing about whether its
/// content may be shown.
pub fn can_run(path: &Path) -> bool {
    let is_stream = path.file_name().is_none_or(|name| name.to_string_lossy().contains(':'));
    let is_git = path.components().any(|part| part.as_os_str().eq_ignore_ascii_case(".git"));
    !is_stream && !is_git && {
        let extension = extension(path);
        is_code(&extension) || matches!(extension.as_str(), "" | "astro" | "ex" | "exs" | "htm" | "html" | "jl" | "pl" | "pyw" | "r")
    }
}

/// Ordinary source that can run, unlike markup, styles and prose.
pub fn eligible_code(relative: &Path) -> bool {
    ordinary(relative) && is_code(&extension(relative))
}

fn is_code(extension: &str) -> bool {
    matches!(
        extension,
        "bat" | "c" | "cc" | "cjs" | "cmd" | "cpp" | "cs" | "cts" | "cxx" | "dart" | "fs" | "go" | "h" | "hh" |
            "hpp" | "java" | "js" | "jsx" | "kt" | "kts" | "lua" | "mjs" | "mts" | "php" | "ps1" | "psm1" |
            "py" | "rb" | "rs" | "scala" | "sh" | "svelte" | "swift" | "ts" | "tsx" | "vue" | "zig"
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

//! Owns whether a source file holds anything that runs in the user's program, by its name and content.

use std::path::Path;

/// TypeScript drops these when it compiles.
const TYPE_DECLARATIONS: &[&str] = &[".d.ts", ".d.mts", ".d.cts"];
/// Only a checker or a test runner loads these.
const CHECKER_CONFIGS: &[&str] = &[
    ".commitlintrc.", ".eslintrc.", ".lintstagedrc.", ".prettierrc.", ".stylelintrc.", "commitlint.config.",
    "cypress.config.", "eslint.config.", "jest.config.", "jest.setup.", "karma.conf.", "knip.config.",
    "lint-staged.config.", "playwright.config.", "prettier.config.", "stylelint.config.", "vitest.config.",
    "vitest.setup.", "vitest.workspace.", "wdio.conf.",
];

/// Reads the file, so call it on a blocking thread. A deleted file is judged by its name.
pub(super) fn holds_program_code(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
    if TYPE_DECLARATIONS.iter().any(|end| name.ends_with(end)) || CHECKER_CONFIGS.iter().any(|start| name.starts_with(start)) {
        return false;
    }
    let source = || std::fs::read_to_string(path).ok();
    match path.extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_ascii_lowercase().as_str() {
        "" => source().is_some_and(|source| source.starts_with("#!")),
        "htm" | "html" => source().is_some_and(|source| has_script(&source)),
        _ => true,
    }
}

/// Whether a page has code of its own, not only a reference to a script or a block of data.
fn has_script(page: &str) -> bool {
    let page = page.to_ascii_lowercase();
    page.match_indices("<script").any(|(at, tag)| {
        let Some((attributes, rest)) = page[at + tag.len()..].split_once('>') else { return false };
        let code = rest.split("</script").next().unwrap_or_default();
        !code.trim().is_empty() && !["json", "importmap", "text/template", "text/html"].iter().any(|data| attributes.contains(data))
    })
}

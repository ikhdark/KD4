//! Owns reading the scripts of a `package.json`.

use codex_shell_command::launch::Package;
use std::path::Path;

/// The nearest at or above the folder, as the package managers look for it.
pub(super) fn package(folder: &Path) -> Option<Package> {
    #[derive(serde::Deserialize)]
    struct Manifest {
        #[serde(default)]
        scripts: std::collections::BTreeMap<String, String>,
    }
    let (folder, text) = folder.ancestors().find_map(|folder| {
        Some((folder, std::fs::read_to_string(folder.join("package.json")).ok()?))
    })?;
    let manifest = serde_json::from_str::<Manifest>(text.trim_start_matches('\u{feff}')).ok()?;
    Some(Package { folder: folder.to_path_buf(), scripts: manifest.scripts })
}

//! Owns the refusal text of the managed lane.

use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

/// A launch that would, or could, write to a managed build directory.
pub(super) struct Occupied {
    pub(super) managed: PathBuf,
    pub(super) refusal: String,
}

impl Occupied {
    /// Cargo would build there, with every way around it.
    pub(super) fn certain(kind: &str, path: &Path, managed: PathBuf, cwd: &Path) -> Self {
        let own_directory = if kind == "build" {
            "--config with build.build-dir set to a directory of your own"
        } else {
            "--target-dir with a directory of your own"
        };
        let refusal = format!(
            "Cargo was not started. Its {kind} directory would be {}, inside the managed build directory {}. Pass {own_directory}, or use the build command that workspace documents.{}",
            path.display(),
            managed.display(),
            lane_entrypoint(cwd),
        );
        Self { managed, refusal }
    }

    /// The launch hides its directory, and this one is in its reach.
    pub(super) fn possible(detail: &str, managed: PathBuf, cwd: &Path) -> Self {
        let refusal = format!(
            "Cargo was not started. {detail} It could be the managed build directory {}. Run cargo itself as program with args and a --target-dir of your own, or use the build command that workspace documents.{}",
            managed.display(),
            lane_entrypoint(cwd),
        );
        Self { managed, refusal }
    }
}

/// The recipe of the managed build when the checkout publishes one, so that a refused launch
/// can be repeated through it without searching the build scripts.
fn lane_entrypoint(cwd: &Path) -> String {
    const RECIPE: &str = "cargo-lane";
    const MAX_JUSTFILE_BYTES: u64 = 512 * 1024;
    for root in cwd.ancestors() {
        let justfile = root.join("justfile");
        let Ok(file) = std::fs::File::open(&justfile) else {
            continue;
        };
        let mut text = String::new();
        if file.take(MAX_JUSTFILE_BYTES).read_to_string(&mut text).is_err() {
            return String::new();
        }
        let published = text.lines().any(|line| {
            line.strip_prefix(RECIPE)
                .is_some_and(|rest| rest.starts_with([' ', ':']))
        });
        return if published {
            format!(
                " Here that is a just recipe: from {}, run `just {RECIPE} auto cargo <the same Cargo arguments>`.",
                root.display()
            )
        } else {
            String::new()
        };
    }
    String::new()
}

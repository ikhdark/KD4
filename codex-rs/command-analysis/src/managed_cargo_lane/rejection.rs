//! Owns the refusal text of the managed lane.

use std::io::Read;
use std::path::Path;

use super::configuration::managed_target;

const NO_SPECIFIC_RUNNER: &str =
    "ordinary Rust workspaces do not require a repository-specific runner.";
const OWNERSHIP_UNREADABLE: &str =
    "Cannot inspect managed target ownership under restricted filesystem read permissions.";

fn rejection_with_guidance(detail: &str, guidance: impl std::fmt::Display) -> String {
    format!(
        "Raw Cargo launch rejected; no build started. {detail} Cargo admission resolves the command's effective target/build directories; {guidance}"
    )
}

pub(super) fn rejected(detail: &str) -> String {
    rejection_with_guidance(
        detail,
        NO_SPECIFIC_RUNNER,
    )
}

/// Build rejection whose remediation matches the tree the command ran in.
/// Inside a tree that publishes a lane marker, the neutral "no repository-specific
/// runner" advice contradicts that tree's own managed entrypoint, so name the
/// marker instead and let the caller consult its documented runner.
pub(super) fn rejected_build(detail: &str, cwd: &Path, allow_native_filesystem_reads: bool) -> String {
    if !allow_native_filesystem_reads {
        return rejected(OWNERSHIP_UNREADABLE);
    }
    match managed_target(cwd) {
        Ok(Some(root)) => rejection_with_guidance(
            detail,
            format_args!(
                "this tree is reserved by a lane marker under {}, so use the managed test/build entrypoint documented for it rather than a raw Cargo command.{}",
                root.display(),
                lane_entrypoint(cwd),
            ),
        ),
        _ => rejected(detail),
    }
}

/// The lane owner's runner recipe when the checkout publishes one, so a
/// rejected launch can be reissued directly instead of searching build
/// scripts for it. Observation only: admission is unchanged, and a checkout
/// without the recipe keeps the neutral remediation.
pub(super) fn lane_entrypoint(cwd: &Path) -> String {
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
                " This checkout publishes it as a just recipe: from {}, run `just {RECIPE} auto cargo <the same Cargo arguments>`.",
                root.display()
            )
        } else {
            String::new()
        };
    }
    String::new()
}

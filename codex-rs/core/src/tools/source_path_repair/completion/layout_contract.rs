//! Owns reading the project's path-layout diagnostic contract.

use std::path::Path;

use codex_verification::reconciliation::Contract;
use serde::Deserialize;

use super::super::inventory;

/// Checkout-root diagnostic contract supplied by the consuming project before
/// the layout operation. It declares observations, not an opt-in, command
/// authorization, or permission to migrate data. See `Manifest` for the shape.
pub(in crate::tools::source_path_repair) const MANIFEST: &str = ".codex/path-layout-diagnostics.json";

pub(super) const MAX_CHANGES: usize = 32;

const MAX_CONTRACT_BYTES: usize = 32 * 1024;

/// Register a version-1 operation with exact checkout-relative transition
/// endpoints. Use the actual executable reaching the project's resolver,
/// not a command that echoes expected output. For example:
///
/// ```json
/// {
///   "version": 1,
///   "operations": [{
///     "from": "state/legacy",
///     "to": "state/current",
///     "default": ["C:/example/tool.exe", "resolve-state"],
///     "explicit": ["C:/example/tool.exe", "resolve-state", "--location", "private-state"],
///     "override_path": "private-state",
///     "preserve": ["state/legacy/records.json", "private-state/records.json"]
///   }]
/// }
/// ```
///
/// Use a read-only resolver with no mutable external dependencies. The default
/// argv must not supply the override; the explicit argv must pass it as a
/// separate argument. The bounded, ordinary checkout-relative `preserve` files
/// must remain byte-identical. This does not infer computed defaults, prove
/// unowned changes, or certify data or consumers outside the checkout.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    version: u32,
    pub(super) operations: Vec<Contract>,
}

pub(super) fn read_manifest(root: &Path) -> Option<Manifest> {
    let bytes = inventory::diagnostic_read(root, MANIFEST, MAX_CONTRACT_BYTES)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
    (manifest.version == 1 && manifest.operations.len() <= MAX_CHANGES).then_some(manifest)
}

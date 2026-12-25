//! Owns copying a local plugin source within fixed limits.

use std::fs;
use std::path::Path;

use crate::store::PluginStoreError;

pub(super) const TARGET_DIRECTORY_NOT_CREATED: &str = "failed to create plugin target directory";
const TOTAL_FILE_BYTES: &str = "total file bytes";

// A local source directory is the package, including dependencies and ordinary
// dotfiles. Budget traversal rather than guessing which names are disposable.
pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_ENTRIES: usize = 100_000;

pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

pub(crate) const MAX_LOCAL_PLUGIN_SOURCE_DEPTH: usize = 128;

#[derive(Default)]
pub(super) struct CopyBudget {
    entries: usize,
    bytes: u64,
}

fn local_copy_budget_exceeded(dimension: &str, limit: impl std::fmt::Display) -> PluginStoreError {
    PluginStoreError::Invalid(format!("local plugin source exceeds {dimension} limit of {limit}"))
}

pub(super) fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    mut budget: Option<&mut CopyBudget>,
    depth: usize,
) -> Result<(), PluginStoreError> {
    if budget.is_some() && depth > MAX_LOCAL_PLUGIN_SOURCE_DEPTH {
        return Err(local_copy_budget_exceeded(
            "depth",
            MAX_LOCAL_PLUGIN_SOURCE_DEPTH,
        ));
    }
    fs::create_dir_all(target)
        .map_err(|err| PluginStoreError::io(TARGET_DIRECTORY_NOT_CREATED, err))?;

    for entry in fs::read_dir(source)
        .map_err(|err| PluginStoreError::io("failed to read plugin source directory", err))?
    {
        let entry =
            entry.map_err(|err| PluginStoreError::io("failed to enumerate plugin source", err))?;
        if let Some(budget) = budget.as_deref_mut() {
            if budget.entries == MAX_LOCAL_PLUGIN_SOURCE_ENTRIES {
                return Err(local_copy_budget_exceeded(
                    "entry count",
                    MAX_LOCAL_PLUGIN_SOURCE_ENTRIES,
                ));
            }
            budget.entries += 1;
        }
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|err| PluginStoreError::io("failed to inspect plugin source entry", err))?;

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &target_path, budget.as_deref_mut(), depth + 1)?;
        } else if file_type.is_file() {
            if let Some(budget) = budget.as_deref_mut() {
                let size = entry
                    .metadata()
                    .map_err(|err| PluginStoreError::io("failed to inspect plugin source file", err))?
                    .len();
                if size > MAX_LOCAL_PLUGIN_SOURCE_BYTES - budget.bytes {
                    return Err(local_copy_budget_exceeded(
                        TOTAL_FILE_BYTES,
                        MAX_LOCAL_PLUGIN_SOURCE_BYTES,
                    ));
                }
            }
            // Preserve filesystem copy semantics (including permissions and
            // filesystem acceleration). Check actual bytes as well as the
            // preflight size in case an independently edited source grew.
            let copied = fs::copy(&source_path, &target_path)
                .map_err(|err| PluginStoreError::io("failed to copy plugin file", err))?;
            if let Some(budget) = budget.as_deref_mut() {
                if copied > MAX_LOCAL_PLUGIN_SOURCE_BYTES - budget.bytes {
                    return Err(local_copy_budget_exceeded(
                        TOTAL_FILE_BYTES,
                        MAX_LOCAL_PLUGIN_SOURCE_BYTES,
                    ));
                }
                budget.bytes += copied;
            }
        } else {
            return Err(PluginStoreError::Invalid(format!(
                "unsupported plugin source entry type: {}",
                source_path.display()
            )));
        }
    }

    Ok(())
}

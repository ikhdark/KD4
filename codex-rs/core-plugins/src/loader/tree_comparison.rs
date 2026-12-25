//! Owns deciding whether an installed plugin tree equals its source.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::io;
use std::path::Path;

use codex_plugin::find_plugin_manifest_path;

/// An unchanged checkout should keep its existing versioned root, including
/// roots installed before refreshes used content comparison. Compare against
/// Store's copy inputs; its generated fallback file is the one extra output.
pub(super) fn installed_tree_matches(source: &Path, installed: &Path, fallback: Option<&str>) -> bool {
    let fallback = fallback.filter(|_| find_plugin_manifest_path(source).is_none());
    let mut budget = PluginTreeComparisonBudget {
        // Publication charges only source entries. The installed tree may
        // also have one generated entry in the traversal: the entire fallback
        // directory (verified separately below) or plugin.json inside it.
        installed_entries: crate::store::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES + usize::from(fallback.is_some()),
        source_entries: crate::store::MAX_LOCAL_PLUGIN_SOURCE_ENTRIES,
        bytes: crate::store::MAX_LOCAL_PLUGIN_SOURCE_BYTES,
    };
    match compare_plugin_tree(source, installed, fallback, 0, &mut budget) {
        Ok(equal) => equal,
        // If we cannot establish equality, let the normal install transaction
        // validate the candidate. Never suppress a repair based on a partial read.
        Err(err) => {
            tracing::debug!(
                target: "codex_core_plugins::loader",
                error = %err, "failed to compare installed marketplace plugin tree"
            );
            false
        }
    }
}

struct PluginTreeComparisonBudget {
    installed_entries: usize,
    source_entries: usize,
    bytes: u64,
}

fn compare_plugin_tree(
    source: &Path,
    installed: &Path,
    fallback: Option<&str>,
    depth: usize,
    budget: &mut PluginTreeComparisonBudget,
) -> io::Result<bool> {
    if depth > crate::store::MAX_LOCAL_PLUGIN_SOURCE_DEPTH {
        return Ok(false);
    }
    let mut remaining = HashSet::new();
    for entry in fs::read_dir(installed)? {
        if budget.installed_entries == 0 {
            return Ok(false);
        }
        budget.installed_entries -= 1;
        remaining.insert(entry?.file_name());
    }

    let has_fallback_dir = depth == 0 && fallback.is_some();
    for entry in fs::read_dir(source)? {
        if budget.source_entries == 0 {
            return Ok(false);
        }
        budget.source_entries -= 1;
        let entry = entry?;
        let name = entry.file_name();
        if !remaining.remove(&name) {
            return Ok(false);
        }
        let installed_entry = installed.join(&name);
        let installed_metadata = fs::symlink_metadata(&installed_entry)?;
        let source_type = entry.file_type()?;
        if has_fallback_dir && name == ".codex-plugin" && !source_type.is_dir() {
            return Ok(false);
        }
        let matches = if source_type.is_dir() && installed_metadata.is_dir() {
            // Only the top-level .codex-plugin directory may gain a file.
            let nested_fallback = if has_fallback_dir && name == ".codex-plugin" {
                fallback
            } else {
                None
            };
            compare_plugin_tree(
                &entry.path(),
                &installed_entry,
                nested_fallback,
                depth + 1,
                budget,
            )?
        } else if source_type.is_file() && installed_metadata.is_file() {
            let metadata = entry.metadata()?;
            let file_size = metadata.len();
            if file_size != installed_metadata.len()
                || file_size > budget.bytes
                || !copied_file_permissions_match(&metadata, &installed_metadata)
            {
                return Ok(false);
            }
            budget.bytes -= file_size;
            plugin_files_match(&entry.path(), &installed_entry, file_size)?
        } else {
            false
        };
        if !matches {
            return Ok(false);
        }
    }

    if let Some(contents) = fallback {
        if depth == 0 && remaining.remove(std::ffi::OsStr::new(".codex-plugin")) {
            let dir = installed.join(".codex-plugin");
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Ok(false);
            }
            let mut entries = fs::read_dir(&dir)?;
            if entries.next().transpose()?.is_none_or(|entry| entry.file_name() != "plugin.json")
                || entries.next().transpose()?.is_some()
                || !fallback_manifest_matches(&dir.join("plugin.json"), contents)?
            {
                return Ok(false);
            }
        } else if depth == 1
            && (!remaining.remove(std::ffi::OsStr::new("plugin.json"))
                || !fallback_manifest_matches(&installed.join("plugin.json"), contents)?)
        {
            return Ok(false);
        }
    }
    Ok(remaining.is_empty())
}

fn copied_file_permissions_match(source: &fs::Metadata, installed: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (source.permissions().mode() & 0o7777) == (installed.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        source.permissions().readonly() == installed.permissions().readonly()
    }
}

fn plugin_files_match(source: &Path, installed: &Path, size: u64) -> io::Result<bool> {
    let mut left = fs::File::open(source)?;
    let mut right = fs::File::open(installed)?;
    let mut left_bytes = [0; 8 * 1024];
    let mut right_bytes = [0; 8 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let chunk = remaining.min(left_bytes.len() as u64) as usize;
        left.read_exact(&mut left_bytes[..chunk])?;
        right.read_exact(&mut right_bytes[..chunk])?;
        if left_bytes[..chunk] != right_bytes[..chunk] {
            return Ok(false);
        }
        remaining -= chunk as u64;
    }
    Ok(left.read(&mut left_bytes[..1])? == 0 && right.read(&mut right_bytes[..1])? == 0)
}

fn fallback_manifest_matches(installed: &Path, contents: &str) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(installed)?;
    if !metadata.is_file() || metadata.len() != contents.len() as u64 {
        return Ok(false);
    }
    let mut bytes = Vec::with_capacity(contents.len());
    fs::File::open(installed)?
        .take(contents.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == contents.as_bytes())
}

//! Owns which version directory is valid and which one is active.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::Path;

use semver::Version;

use super::INSTALL_OWNER_FILE;
use super::PLUGIN_INSTALL_METADATA_FILE;
use super::REMOTE_PLUGIN_INSTALL_METADATA_FILE;

pub const DEFAULT_PLUGIN_VERSION: &str = "local";

pub fn validate_plugin_version_segment(plugin_version: &str) -> Result<(), String> {
    if [REMOTE_PLUGIN_INSTALL_METADATA_FILE, PLUGIN_INSTALL_METADATA_FILE, INSTALL_OWNER_FILE]
        .iter().any(|reserved| plugin_version.eq_ignore_ascii_case(reserved)) {
        return Err(
            "invalid plugin version: reserved install metadata filename".to_string(),
        );
    }
    if plugin_version.is_empty() {
        return Err("invalid plugin version: must not be empty".to_string());
    }
    if matches!(plugin_version, "." | "..") {
        return Err("invalid plugin version: path traversal is not allowed".to_string());
    }
    if !plugin_version
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '+'))
    {
        return Err(
            "invalid plugin version: only ASCII letters, digits, `.`, `+`, `_`, and `-` are allowed"
                .to_string(),
        );
    }
    Ok(())
}

pub(super) fn active_plugin_version_in(base: &Path) -> Option<String> {
    let entries = fs::read_dir(base).ok()?;
    select_active_plugin_version(entries.map(|entry| {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            return Ok(None);
        }
        Ok(entry.file_name().into_string().ok())
    }))
}

// Choose an active version only after successfully inspecting every directory entry.
fn select_active_plugin_version(
    entries: impl IntoIterator<Item = io::Result<Option<String>>>,
) -> Option<String> {
    let mut selected: Option<String> = None;
    for entry in entries {
        if let Some(version) = entry.ok()?
            && validate_plugin_version_segment(&version).is_ok()
            && (version == DEFAULT_PLUGIN_VERSION
                || selected.as_deref().is_none_or(|previous| {
                    previous != DEFAULT_PLUGIN_VERSION
                        && compare_plugin_versions(&version, previous) == Ordering::Greater
                }))
        {
            selected = Some(version);
        }
    }
    selected
}

fn compare_plugin_versions(left: &str, right: &str) -> Ordering {
    match (Version::parse(left), Version::parse(right)) {
        (Ok(left), Ok(right)) => left.cmp(&right),
        (Ok(_), Err(_)) => Ordering::Greater,
        (Err(_), Ok(_)) => Ordering::Less,
        (Err(_), Err(_)) => left.cmp(right),
    }
}

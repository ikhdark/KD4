// Adapted from path-absolutize 3.1.1:
// Copyright (c) 2018 magiclen.org (Ron Li)
// Licensed under the MIT License.
//
// Keep this implementation local so explicit-base normalization can be
// infallible for `AbsolutePathBuf::resolve_path_against_base` and
// `AbsolutePathBuf::join`; only current-working-directory lookup remains
// fallible.

use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

pub(super) fn absolutize(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(normalize_path(path));
    }

    Ok(normalize_path(&path_with_process_base(path, &std::env::current_dir()?)?))
}

pub(super) fn absolutize_from(path: &Path, base_path: &Path) -> PathBuf {
    normalize_path(&path_with_base(path, base_path))
}

fn normalize_path(path: &Path) -> PathBuf {
    // Verbatim components (including dots and trailing spaces) have different
    // filesystem semantics. Safe prefixes were already simplified by dunce.
    #[cfg(windows)]
    if matches!(path.components().next(), Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim())
    {
        return path.to_path_buf();
    }
    // Keep the declared slash convention of slash-leading UNC paths. Building
    // them with PathBuf::push otherwise changes only the tail to backslashes,
    // which loses the serialized spelling of opaque Windows path URIs.
    #[cfg(windows)]
    let slash_unc = path.as_os_str().as_encoded_bytes().starts_with(b"/")
        && matches!(path.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::UNC(_, _)));
    #[cfg(not(windows))]
    let slash_unc = false;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::RootDir if slash_unc => {
                normalized.as_mut_os_string().push("/");
            }
            Component::Normal(name) if slash_unc => {
                if !normalized.as_os_str().as_encoded_bytes().ends_with(b"/") {
                    normalized.as_mut_os_string().push("/");
                }
                normalized.as_mut_os_string().push(name);
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }

    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

pub(super) fn path_with_base(path: &Path, base_path: &Path) -> PathBuf {
    if path.is_absolute() || path.has_root() {
        return base_path.join(path);
    }

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return base_path.join(path);
    };

    let mut path = if drive_letter(base_path).is_some_and(|base| Some(base) == drive_letter(path)) {
        base_path.to_path_buf()
    } else {
        // The infallible explicit-base APIs do not consult per-drive process
        // state. For a different drive their deterministic base is its root,
        // never the unrelated drive's directory tail.
        PathBuf::from(prefix.as_os_str()).join(std::path::MAIN_SEPARATOR_STR)
    };
    for component in components {
        path.push(component.as_os_str());
    }
    path
}

#[cfg(windows)]
fn drive_letter(path: &Path) -> Option<u8> {
    use std::path::Prefix;
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => Some(drive.to_ascii_uppercase()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn drive_letter(_path: &Path) -> Option<u8> {
    None
}

pub(super) fn drive_relative_without_base(path: &Path, base: &Path) -> bool {
    !path.has_root() && drive_letter(path).is_some_and(|drive| drive_letter(base) != Some(drive))
}

/// Use the native per-drive directory when the process context is authoritative.
pub(super) fn path_with_process_base(path: &Path, cwd: &Path) -> std::io::Result<PathBuf> {
    if drive_relative_without_base(path, cwd) {
        std::path::absolute(path)
    } else {
        Ok(path_with_base(path, cwd))
    }
}


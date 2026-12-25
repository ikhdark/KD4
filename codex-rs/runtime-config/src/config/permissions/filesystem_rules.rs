//! Owns the syntax of filesystem entries in a permission profile.

use std::borrow::Cow;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use codex_config::permissions_toml::FilesystemPermissionToml;
use codex_config::permissions_toml::FilesystemPermissionsToml;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_protocol::permissions::project_roots_glob_pattern;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::is_windows_absolute_path;
use codex_utils_absolute_path::normalize_windows_device_path;

// Share path validation and error ordering between catalog checks and policy construction.
// Catalog checks retain neither entries nor diagnostics from unselected profiles.
pub(super) fn visit_filesystem_permissions(
    filesystem: Option<&FilesystemPermissionsToml>,
    mut entries: Option<&mut Vec<FileSystemSandboxEntry>>,
    mut startup_warnings: Option<&mut Vec<String>>,
) -> io::Result<Option<usize>> {
    if let Some(filesystem) = filesystem {
        for (path, permission) in &filesystem.entries {
            visit_filesystem_permission(
                path,
                permission,
                entries.as_deref_mut(),
                startup_warnings.as_deref_mut(),
            )?;
        }
    }
    validate_glob_scan_max_depth(filesystem.and_then(|filesystem| filesystem.glob_scan_max_depth))
}

fn visit_filesystem_permission(
    path: &str,
    permission: &FilesystemPermissionToml,
    mut entries: Option<&mut Vec<FileSystemSandboxEntry>>,
    mut startup_warnings: Option<&mut Vec<String>>,
) -> io::Result<()> {
    let mut add_entry = |path, access| {
        if let Some(entries) = entries.as_deref_mut() {
            entries.push(FileSystemSandboxEntry { path, access });
        }
    };
    match permission {
        FilesystemPermissionToml::Access(access) => {
            add_entry(
                compile_filesystem_access_path(path, *access, startup_warnings)?,
                *access,
            );
        }
        FilesystemPermissionToml::Scoped(scoped_entries) => {
            for (subpath, access) in scoped_entries {
                if matches!(parse_special_path(path), Some(FileSystemSpecialPath::Unknown { .. })) {
                    add_entry(
                        compile_scoped_filesystem_path(path, subpath, startup_warnings.as_deref_mut())?,
                        *access,
                    );
                    continue;
                }
                let has_glob = contains_glob_chars(subpath);
                let can_compile_as_pattern = match parse_special_path(path) {
                    Some(FileSystemSpecialPath::ProjectRoots { .. }) | None => true,
                    Some(_) => false,
                };
                let compiled_path =
                    if has_glob && *access == FileSystemAccessMode::Deny && can_compile_as_pattern {
                        // Scoped glob syntax is a first-class filesystem policy pattern.
                        FileSystemPath::GlobPattern {
                            pattern: compile_scoped_filesystem_pattern(path, subpath, *access)?,
                        }
                    } else {
                        let subpath = compile_read_write_glob_path(subpath, *access)?;
                        compile_scoped_filesystem_path(path, subpath, startup_warnings.as_deref_mut())?
                    };
                add_entry(compiled_path, *access);
            }
        }
    }
    Ok(())
}

fn compile_filesystem_access_path(
    path: &str,
    access: FileSystemAccessMode,
    startup_warnings: Option<&mut Vec<String>>,
) -> io::Result<FileSystemPath> {
    if !contains_glob_chars(path) {
        return compile_filesystem_path(path, startup_warnings);
    }

    if access == FileSystemAccessMode::Deny {
        // At this point `path` is an unscoped filesystem table key. Top-level
        // glob deny entries still go through the absolute-path parser before
        // becoming policy patterns; relative project-root glob syntax is
        // handled by `compile_scoped_filesystem_pattern`.
        return Ok(FileSystemPath::GlobPattern {
            pattern: parse_absolute_path(path)?.to_string_lossy().into_owned(),
        });
    }

    let path = compile_read_write_glob_path(path, access)?;
    compile_filesystem_path(path, startup_warnings)
}

fn compile_filesystem_path(
    path: &str,
    startup_warnings: Option<&mut Vec<String>>,
) -> io::Result<FileSystemPath> {
    if let Some(special) = parse_special_path(path) {
        maybe_push_unknown_special_path_warning(&special, startup_warnings);
        return Ok(FileSystemPath::Special { value: special });
    }

    let path = parse_absolute_path(path)?;
    Ok(FileSystemPath::Path { path })
}

fn compile_scoped_filesystem_path(
    path: &str,
    subpath: &str,
    startup_warnings: Option<&mut Vec<String>>,
) -> io::Result<FileSystemPath> {
    if subpath == "." {
        return compile_filesystem_path(path, startup_warnings);
    }

    if let Some(special) = parse_special_path(path) {
        let subpath = parse_relative_subpath(subpath)?;
        let special = match special {
            FileSystemSpecialPath::ProjectRoots { .. } => Ok(FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(Some(subpath)),
            }),
            FileSystemSpecialPath::Unknown { path, .. } => Ok(FileSystemPath::Special {
                value: FileSystemSpecialPath::unknown(path, Some(subpath)),
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("filesystem path `{path}` does not support nested entries"),
            )),
        }?;
        if let FileSystemPath::Special { value } = &special {
            maybe_push_unknown_special_path_warning(value, startup_warnings);
        }
        return Ok(special);
    }

    let subpath = parse_relative_subpath(subpath)?;
    let base = parse_absolute_path(path)?;
    let path = AbsolutePathBuf::resolve_path_against_base(&subpath, base.as_path());
    Ok(FileSystemPath::Path { path })
}

fn compile_scoped_filesystem_pattern(
    path: &str,
    subpath: &str,
    access: FileSystemAccessMode,
) -> io::Result<String> {
    // Pattern entries currently mean deny-read only. Supporting broader access
    // modes here would imply glob-based read/write allow semantics that the
    // sandbox policy does not express yet.
    if access != FileSystemAccessMode::Deny {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("filesystem glob subpath `{subpath}` only supports `deny` access"),
        ));
    }
    let subpath = parse_relative_subpath(subpath)?;

    match parse_special_path(path) {
        Some(FileSystemSpecialPath::ProjectRoots { .. }) => {
            // Keep `:workspace_roots` glob patterns symbolic until the active
            // workspace roots are known, then materialize them for cwd and any
            // runtime/profile-added workspace roots together.
            Ok(project_roots_glob_pattern(&subpath))
        }
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("filesystem path `{path}` does not support nested entries"),
        )),
        None => {
            let base = parse_absolute_path(path)?;
            Ok(base.join(&subpath).to_string_lossy().into_owned())
        }
    }
}

fn compile_read_write_glob_path(path: &str, access: FileSystemAccessMode) -> io::Result<&str> {
    if !contains_glob_chars(path) {
        return Ok(path);
    }

    let path_without_trailing_glob = remove_trailing_glob_suffix(path);
    if !contains_glob_chars(path_without_trailing_glob) {
        return Ok(path_without_trailing_glob);
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "filesystem glob path `{path}` only supports `deny` access; use an exact path or trailing `/**` for `{access}` subtree access"
        ),
    ))
}

pub(super) fn unsupported_read_write_glob_paths(filesystem: &FilesystemPermissionsToml) -> Vec<String> {
    let mut patterns = Vec::new();
    for (path, permission) in &filesystem.entries {
        match permission {
            FilesystemPermissionToml::Access(access) => {
                if *access != FileSystemAccessMode::Deny
                    && contains_glob_chars(remove_trailing_glob_suffix(path))
                {
                    patterns.push(path.clone());
                }
            }
            FilesystemPermissionToml::Scoped(scoped_entries) => {
                for (subpath, access) in scoped_entries {
                    if *access != FileSystemAccessMode::Deny
                        && contains_glob_chars(remove_trailing_glob_suffix(subpath))
                    {
                        patterns.push(format!("{path}/{subpath}"));
                    }
                }
            }
        }
    }
    patterns
}

fn validate_glob_scan_max_depth(max_depth: Option<usize>) -> io::Result<Option<usize>> {
    match max_depth {
        Some(0) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "glob_scan_max_depth must be at least 1",
        )),
        _ => Ok(max_depth),
    }
}

fn contains_glob_chars(path: &str) -> bool {
    contains_glob_chars_for_platform(path, cfg!(windows))
}

fn contains_glob_chars_for_platform(path: &str, is_windows: bool) -> bool {
    // Namespace punctuation is not glob syntax, even when the device spelling
    // must be retained to preserve an exact filename's identity.
    let path = if is_windows {
        path.strip_prefix(r"\\?\")
            .or_else(|| path.strip_prefix(r"\\.\"))
            .filter(|tail| {
                let bytes = tail.as_bytes();
                tail.starts_with(r"UNC\")
                    || (bytes.len() >= 3
                        && bytes[0].is_ascii_alphabetic()
                        && bytes[1] == b':'
                        && matches!(bytes[2], b'\\' | b'/'))
            })
            .unwrap_or(path)
    } else {
        path
    };
    path.chars().any(|ch| matches!(ch, '*' | '?' | '['))
}

fn remove_trailing_glob_suffix(path: &str) -> &str {
    let Some(root) = path.strip_suffix("/**") else {
        return path;
    };
    if root.is_empty() || (root.ends_with(':') && root.as_bytes().iter().rev().nth(1)
        .is_some_and(u8::is_ascii_alphabetic) && (root.len() == 2 || (root.starts_with(r"\\?\") || root.starts_with(r"\\.\"))))
    {
        // Keep the slash belonging to / or to a drive root, not the glob.
        &path[..path.len() - 2]
    } else {
        root
    }
}

// The names of the special paths, for this parser and for writing a built-in
// profile back as configuration.
pub(super) const ROOT_PATH_NAME: &str = ":root";
pub(super) const MINIMAL_PATH_NAME: &str = ":minimal";
pub(super) const WORKSPACE_ROOTS_PATH_NAME: &str = ":workspace_roots";
pub(super) const TMPDIR_PATH_NAME: &str = ":tmpdir";

// WARNING: keep this parser forward-compatible.
// Adding a new `:special_path` must not make older Codex versions reject the
// config. Unknown values intentionally round-trip through
// `FileSystemSpecialPath::Unknown` so they can be surfaced as warnings and
// ignored, rather than aborting config load.
fn parse_special_path(path: &str) -> Option<FileSystemSpecialPath> {
    match path {
        ROOT_PATH_NAME => Some(FileSystemSpecialPath::Root),
        MINIMAL_PATH_NAME => Some(FileSystemSpecialPath::Minimal),
        WORKSPACE_ROOTS_PATH_NAME => Some(FileSystemSpecialPath::project_roots(/*subpath*/ None)),
        TMPDIR_PATH_NAME => Some(FileSystemSpecialPath::Tmpdir),
        _ if path.starts_with(':') => {
            Some(FileSystemSpecialPath::unknown(path, /*subpath*/ None))
        }
        _ => None,
    }
}

fn parse_absolute_path(path: &str) -> io::Result<AbsolutePathBuf> {
    parse_absolute_path_for_platform(path, cfg!(windows))
}

fn parse_absolute_path_for_platform(path: &str, is_windows: bool) -> io::Result<AbsolutePathBuf> {
    let path_ref = normalize_absolute_path_for_platform(path, is_windows);
    if !is_absolute_path_for_platform(path, path_ref.as_ref(), is_windows)
        && path != "~"
        && !path.starts_with("~/")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("filesystem path `{path}` must be absolute, use `~/...`, or start with `:`"),
        ));
    }
    AbsolutePathBuf::from_absolute_path(path_ref.as_ref())
}

fn is_absolute_path_for_platform(path: &str, normalized_path: &Path, is_windows: bool) -> bool {
    if is_windows {
        is_windows_absolute_path(path)
            || is_windows_absolute_path(&normalized_path.to_string_lossy())
    } else {
        normalized_path.is_absolute()
    }
}

fn normalize_absolute_path_for_platform(path: &str, is_windows: bool) -> Cow<'_, Path> {
    if !is_windows {
        return Cow::Borrowed(Path::new(path));
    }

    match normalize_windows_device_path(path) {
        Some(normalized) => Cow::Owned(PathBuf::from(normalized)),
        None => Cow::Borrowed(Path::new(path)),
    }
}

fn parse_relative_subpath(subpath: &str) -> io::Result<PathBuf> {
    let path = Path::new(subpath);
    if !subpath.is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Ok(path.to_path_buf());
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "filesystem subpath `{}` must be a descendant path without `.` or `..` components",
            path.display()
        ),
    ))
}

fn maybe_push_unknown_special_path_warning(
    special: &FileSystemSpecialPath,
    startup_warnings: Option<&mut Vec<String>>,
) {
    let Some(startup_warnings) = startup_warnings else {
        return;
    };
    let FileSystemSpecialPath::Unknown { path, subpath } = special else {
        return;
    };
    startup_warnings.push(match subpath.as_deref() {
        Some(subpath) => format!(
            "Configured filesystem path `{path}` with nested entry `{}` is not recognized by this version of Codex and will be ignored. Upgrade Codex if this path is required.",
            subpath.display()
        ),
        None => format!(
            "Configured filesystem path `{path}` is not recognized by this version of Codex and will be ignored. Upgrade Codex if this path is required."
        ),
    });
}

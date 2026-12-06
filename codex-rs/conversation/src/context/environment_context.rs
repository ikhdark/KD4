use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;

/// Desktop's per-session output directory,
/// `<codex_home>/visualizations/YYYY/MM/DD/<uuid>`. It is unique per thread and
/// is neither model-relevant context nor a runtime setting.
pub fn is_session_visualization_directory(codex_home: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(codex_home.join("visualizations")) else {
        return false;
    };
    let parts = relative
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>();
    parts.len() == 4
        && chrono::NaiveDate::parse_from_str(
            &format!("{}/{}/{}", parts[0], parts[1], parts[2]),
            "%Y/%m/%d",
        )
        .is_ok()
        && uuid::Uuid::parse_str(&parts[3]).is_ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSystemContext {
    workspace_roots: Vec<AbsolutePathBuf>,
    permission_profile: FileSystemPermissionProfileContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileSystemPermissionProfileContext {
    Managed(ManagedFileSystemContext),
    Disabled,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManagedFileSystemContext {
    Restricted {
        entries: Vec<FileSystemSandboxEntry>,
        glob_scan_max_depth: Option<usize>,
    },
    Unrestricted,
}

impl FileSystemContext {
    pub fn from_permission_profile(
        permission_profile: &PermissionProfile,
        workspace_roots: &[AbsolutePathBuf],
    ) -> Self {
        let permission_profile = permission_profile
            .clone()
            .materialize_project_roots_with_workspace_roots(workspace_roots);
        // Deduplicate prompt facts only; materialization above still consumes
        // the original roots in the order supplied by the permission owner.
        let mut seen = HashSet::new();
        let workspace_roots = workspace_roots
            .iter()
            .filter(|root| seen.insert(*root))
            .cloned()
            .collect();
        let permission_profile = match permission_profile {
            PermissionProfile::Managed { file_system, .. } => {
                FileSystemPermissionProfileContext::Managed(ManagedFileSystemContext::from(
                    file_system,
                ))
            }
            PermissionProfile::Disabled => FileSystemPermissionProfileContext::Disabled,
            PermissionProfile::External { .. } => FileSystemPermissionProfileContext::External,
        };
        Self {
            workspace_roots,
            permission_profile,
        }
    }

    /// Hide Desktop's per-session output directory in the prompt only. Runtime
    /// permissions and the actual workspace roots remain unchanged.
    pub fn without_session_visualizations(mut self, codex_home: &Path) -> Self {
        let is_session_directory =
            |path: &Path| is_session_visualization_directory(codex_home, path);
        self.workspace_roots
            .retain(|root| !is_session_directory(root.as_path()));
        if let FileSystemPermissionProfileContext::Managed(ManagedFileSystemContext::Restricted {
            entries,
            ..
        }) = &mut self.permission_profile
        {
            entries.retain(|entry| {
                entry.access == FileSystemAccessMode::Deny
                    || !matches!(&entry.path, FileSystemPath::Path { path }
                        if is_session_directory(path.as_path()))
            });
        }
        self
    }

    /// Render the escaped, model-visible filesystem facts.
    pub fn render(&self) -> String {
        let mut rendered = "<filesystem>".to_string();
        if !self.workspace_roots.is_empty() {
            rendered.push_str("<workspace_roots>");
            for root in &self.workspace_roots {
                push_path_element(&mut rendered, "root", root.as_path());
            }
            rendered.push_str("</workspace_roots>");
        }
        self.permission_profile.render(&mut rendered);
        rendered.push_str("</filesystem>");
        rendered
    }
}

impl From<ManagedFileSystemPermissions> for ManagedFileSystemContext {
    fn from(file_system: ManagedFileSystemPermissions) -> Self {
        match file_system {
            ManagedFileSystemPermissions::Restricted {
                mut entries,
                glob_scan_max_depth,
            } => {
                dedupe_file_system_entries(&mut entries);
                Self::Restricted {
                    entries,
                    glob_scan_max_depth: glob_scan_max_depth.map(usize::from),
                }
            }
            ManagedFileSystemPermissions::Unrestricted => Self::Unrestricted,
        }
    }
}

impl FileSystemPermissionProfileContext {
    fn render(&self, rendered: &mut String) {
        match self {
            Self::Managed(file_system) => {
                rendered.push_str("<permission_profile type=\"managed\">");
                file_system.render(rendered);
                rendered.push_str("</permission_profile>");
            }
            Self::Disabled => {
                rendered.push_str(
                    "<permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile>",
                );
            }
            Self::External => {
                rendered.push_str(
                    "<permission_profile type=\"external\"><file_system type=\"external\" /></permission_profile>",
                );
            }
        }
    }
}

impl ManagedFileSystemContext {
    fn render(&self, rendered: &mut String) {
        match self {
            Self::Restricted {
                entries,
                glob_scan_max_depth,
            } => {
                if entries.is_empty() && glob_scan_max_depth.is_none() {
                    rendered.push_str("<file_system type=\"restricted\" />");
                    return;
                }

                rendered.push_str("<file_system type=\"restricted\"");
                if let Some(glob_scan_max_depth) = glob_scan_max_depth {
                    let _ = write!(rendered, " glob_scan_max_depth=\"{glob_scan_max_depth}\"");
                }
                rendered.push('>');
                for entry in entries {
                    render_file_system_entry(rendered, entry);
                }
                rendered.push_str("</file_system>");
            }
            Self::Unrestricted => {
                rendered.push_str("<file_system type=\"unrestricted\" />");
            }
        }
    }
}

fn render_file_system_entry(rendered: &mut String, entry: &FileSystemSandboxEntry) {
    rendered.push_str("<entry access=\"");
    let access = entry.access.to_string();
    rendered.push_str(&access);
    if entry.access == FileSystemAccessMode::Deny {
        rendered.push_str("\" escalatable=\"false");
    }
    rendered.push_str("\">");
    match &entry.path {
        FileSystemPath::Path { path } => {
            push_path_element(rendered, "path", path.as_path());
        }
        FileSystemPath::GlobPattern { pattern } => {
            push_text_element(rendered, "glob", pattern);
        }
        FileSystemPath::Special { value } => {
            render_special_path(rendered, value);
        }
    }
    rendered.push_str("</entry>");
}

fn render_special_path(rendered: &mut String, value: &FileSystemSpecialPath) {
    let (base, subpath) = match value {
        FileSystemSpecialPath::Root => (":root", None),
        FileSystemSpecialPath::Minimal => (":minimal", None),
        FileSystemSpecialPath::ProjectRoots { subpath } => (":workspace_roots", subpath.as_deref()),
        FileSystemSpecialPath::Tmpdir => (":tmpdir", None),
        FileSystemSpecialPath::SlashTmp => (":slash_tmp", None),
        FileSystemSpecialPath::Unknown { path, subpath } => (path.as_str(), subpath.as_deref()),
    };
    match subpath {
        None => push_text_element(rendered, "special", base),
        Some(subpath) => match subpath.to_str() {
            Some(path) => push_text_element(rendered, "special", &format!("{base}/{path}")),
            None => {
                let (encoding, encoded) = encoded_native_path(subpath);
                let _ = write!(
                    rendered, "<special subpath_encoding=\"{encoding}\" subpath=\"{encoded}\">"
                );
                push_xml_escaped_text(rendered, base);
                rendered.push_str("</special>");
            }
        },
    }
}

fn push_path_element(rendered: &mut String, name: &str, path: &Path) {
    if let Some(text) = path.to_str() {
        push_text_element(rendered, name, text);
    } else {
        let (encoding, encoded) = encoded_native_path(path);
        let _ = write!(rendered, "<{name} encoding=\"{encoding}\">{encoded}</{name}>");
    }
}

// Label the native encoding rather than display a lossy spelling that could
// refer to another real file. The hex payload is reversible on its host.
#[cfg(unix)]
fn encoded_native_path(path: &Path) -> (&'static str, String) {
    use std::os::unix::ffi::OsStrExt;
    ("unix-path-bytes-hex", hex::encode(path.as_os_str().as_bytes()))
}

#[cfg(windows)]
fn encoded_native_path(path: &Path) -> (&'static str, String) {
    use std::os::windows::ffi::OsStrExt;
    let mut encoded = String::new();
    for unit in path.as_os_str().encode_wide() {
        for byte in unit.to_le_bytes() {
            let _ = write!(encoded, "{byte:02x}");
        }
    }
    ("windows-path-utf16le-hex", encoded)
}

fn dedupe_file_system_entries(entries: &mut Vec<FileSystemSandboxEntry>) {
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.clone()));
}

fn push_text_element(rendered: &mut String, name: &str, value: &str) {
    rendered.push('<');
    rendered.push_str(name);
    rendered.push('>');
    push_xml_escaped_text(rendered, value);
    rendered.push_str("</");
    rendered.push_str(name);
    rendered.push('>');
}

pub(crate) fn push_xml_escaped_text(rendered: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => rendered.push_str("&amp;"),
            '<' => rendered.push_str("&lt;"),
            '>' => rendered.push_str("&gt;"),
            _ => rendered.push(ch),
        }
    }
}

pub(crate) fn push_xml_escaped_attribute(rendered: &mut String, value: &str) {
    for part in value.split_inclusive('"') {
        if let Some(text) = part.strip_suffix('"') {
            push_xml_escaped_text(rendered, text);
            rendered.push_str("&quot;");
        } else {
            push_xml_escaped_text(rendered, part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filesystem_prompt_deduplicates_exact_roots_in_first_seen_order() {
        let first = AbsolutePathBuf::try_from(std::path::PathBuf::from(r"C:\Repo")).unwrap();
        let second = AbsolutePathBuf::try_from(std::path::PathBuf::from(r"C:\Other")).unwrap();
        let projection = |roots: &[AbsolutePathBuf]| {
            FileSystemContext::from_permission_profile(&PermissionProfile::Disabled, roots)
                .render()
        };
        assert_eq!(
            projection(&[first.clone(), second.clone(), first.clone()]),
            projection(&[first.clone(), second.clone()])
        );
        assert_ne!(projection(&[second.clone(), first.clone()]), projection(&[first.clone(), second]));
        assert_ne!(projection(&[]), projection(&[first]));
    }
}

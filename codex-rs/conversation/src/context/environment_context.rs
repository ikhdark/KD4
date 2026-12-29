//! Owns rendering the filesystem facts of the environment context.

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

/// Render the escaped, model-visible workspace roots. Desktop's per-session
/// output directory is hidden here only; the actual roots keep it.
pub fn render_filesystem(workspace_roots: &[AbsolutePathBuf], codex_home: &Path) -> String {
    let mut rendered = "<filesystem>".to_string();
    let mut seen = HashSet::new();
    let mut roots = workspace_roots
        .iter()
        .filter(|root| !is_session_visualization_directory(codex_home, root.as_path()) && seen.insert(*root))
        .peekable();
    if roots.peek().is_some() {
        rendered.push_str("<workspace_roots>");
        for root in roots {
            push_path_element(&mut rendered, "root", root.as_path());
        }
        rendered.push_str("</workspace_roots>");
    }
    rendered.push_str("</filesystem>");
    rendered
}

fn push_path_element(rendered: &mut String, name: &str, path: &Path) {
    if let Some(text) = path.to_str() {
        push_text_element(rendered, name, text);
    } else {
        let encoded = encoded_native_path(path);
        let _ = write!(rendered, "<{name} encoding=\"{NATIVE_PATH_ENCODING}\">{encoded}</{name}>");
    }
}

// Label the native encoding rather than display a lossy spelling that could
// refer to another real file. The hex payload is reversible on its host.
const NATIVE_PATH_ENCODING: &str = "windows-path-utf16le-hex";

fn encoded_native_path(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    let mut encoded = String::new();
    for unit in path.as_os_str().encode_wide() {
        for byte in unit.to_le_bytes() {
            let _ = write!(encoded, "{byte:02x}");
        }
    }
    encoded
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

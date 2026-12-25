//! Owns which grammar a file path selects.

use codex_protocol::artifact::StructuralExtension;

const JAVASCRIPT: &str = "JavaScript";

pub(super) fn has_extension(path: &str, extension: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(extension))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceKind {
    Rust,
    Python,
    PowerShell,
    JavaScript,
    TypeScript,
    Tsx,
}

impl SourceKind {
    pub(super) fn is_typescript(self) -> bool {
        matches!(self, Self::TypeScript | Self::Tsx)
    }

    pub(super) fn is_javascript(self) -> bool {
        self.is_typescript() || self == Self::JavaScript
    }
}

pub(super) fn source_kind(path: &str) -> Option<SourceKind> {
    use StructuralExtension as Ext;

    let (_, suffix) = path.rsplit_once('.')?;
    let extension = Ext::ALL.iter().find(|ext| suffix.eq_ignore_ascii_case(ext.as_str()))?;
    Some(match extension {
        Ext::Rs => SourceKind::Rust,
        Ext::Py => SourceKind::Python,
        Ext::Ps1 | Ext::Psm1 => SourceKind::PowerShell,
        Ext::Js | Ext::Mjs | Ext::Cjs | Ext::Jsx => SourceKind::JavaScript,
        Ext::Ts | Ext::Mts | Ext::Cts => SourceKind::TypeScript,
        Ext::Tsx => SourceKind::Tsx,
    })
}

pub(in crate::source) fn is_powershell(path: &str) -> bool {
    source_kind(path) == Some(SourceKind::PowerShell)
}

pub(super) fn is_javascript(path: &str) -> bool {
    source_kind(path).is_some_and(SourceKind::is_javascript)
}

pub(in crate::source) fn source_language(path: &str) -> Option<(&'static str, tree_sitter::Language)> {
    Some(match source_kind(path)? {
        SourceKind::Rust => ("Rust", tree_sitter_rust::LANGUAGE.into()),
        SourceKind::Python => ("Python", tree_sitter_python::LANGUAGE.into()),
        SourceKind::PowerShell => ("PowerShell", tree_sitter_powershell::LANGUAGE.into()),
        SourceKind::JavaScript => (JAVASCRIPT, tree_sitter_javascript::LANGUAGE.into()),
        SourceKind::TypeScript => ("TypeScript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        SourceKind::Tsx => ("TSX", tree_sitter_typescript::LANGUAGE_TSX.into()),
    })
}

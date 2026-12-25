//! Owns the results that tie file bytes to the exact revision they were read from.

use super::text_diagnostics::TextDiagnostics;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRangeRead {
    pub bytes: Vec<u8>,
    pub file_bytes: u64,
    /// Weak opened-object identity and metadata revision. Equal tokens do not
    /// establish that the bytes from different reads came from one version.
    pub revision: String,
}

/// SHA-256 of the bytes observed from one opened regular file; no bytes are
/// retained. With concurrent writers, this is not a point-in-time snapshot.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDigest {
    /// Lowercase hexadecimal SHA-256.
    pub sha256: String,
    pub file_bytes: u64,
    /// The same opaque opened-object revision as [`FileRangeRead::revision`].
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_diagnostics: Option<TextDiagnostics>,
}

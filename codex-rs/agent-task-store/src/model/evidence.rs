//! Producer evidence, command identity, and verification of bound inputs.

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::validation::has_nonblank_executable;
use codex_protocol::validation::is_normalized_repository_relative_scope;
use serde::Deserialize;
use serde::Serialize;

use crate::AttemptId;

/// Canonical execution identity shared by assignment admission and producers.
pub fn required_command_argv(requirement: &str) -> Option<Vec<String>> {
    serde_json::from_str::<Vec<String>>(requirement).ok().or_else(|| shlex::split(requirement))
        .filter(|argv| has_nonblank_executable(argv))
}

/// A source inspection must identify a file, never the repository root.
pub(crate) fn inspection_path(requirement: &str) -> Option<&str> {
    requirement
        .strip_prefix("inspect:")
        .filter(|path| *path != "." && is_normalized_repository_relative_scope(path))
}

/// New assignments and plan proof bindings exclude colons even in nested names.
/// Historical inspection results retain their original path rules.
pub fn is_inspection_requirement(requirement: &str) -> bool {
    inspection_path(requirement).is_some_and(|path| !path.contains(':'))
}

/// Settled native command observation. Only the execution owner can bind
/// an exact set of observed inputs. Legacy unbound receipts stay historical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeCommandResult {
    pub kind: String,
    pub argv: Vec<String>,
    pub call_id: String,
    pub status: crate::ValidationCallStatus,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub input_fingerprints: std::collections::BTreeMap<std::path::PathBuf, String>,
}

pub(crate) type NativeInputFingerprints = std::collections::BTreeMap<
    std::path::PathBuf, (String, u64),
>;

impl NativeCommandResult {
    pub const KIND: &'static str = "native_command_execution_v1";
    pub const REVISION_MISMATCH: &'static str = "source or binary revision no longer matches the retained receipt";

    pub fn is_success(&self, call_id: &str) -> bool {
        self.kind == Self::KIND
            && self.call_id == call_id
            && !call_id.trim().is_empty()
            && self.status.is_success()
            && has_nonblank_executable(&self.argv)
    }

    /// The native execution owner currently binds only this closed Node syntax workload.
    pub fn closed_syntax_operands(argv: &[String]) -> Option<(&std::path::Path, &std::path::Path)> {
        use std::path::{Component, Path};
        let [program, flag, source] = argv else { return None; };
        let tool = Path::new(program);
        let source_path = Path::new(source);
        if !tool.is_absolute() || !tool.file_name()?.to_str()?.eq_ignore_ascii_case("node.exe")
            || !matches!(flag.as_str(), "--check" | "-c")
            || source.starts_with('-') || source_path.extension()?.to_str()? != "cjs"
            || (!source_path.is_absolute()
                && (source_path.has_root() || matches!(source_path.components().next(), Some(Component::Prefix(_)))))
            || source_path.components().chain(tool.components()).any(|part| part == Component::ParentDir)
        {
            return None;
        }
        Some((tool, source_path))
    }

    /// Bind the criterion's literal source operand separately from repository containment.
    pub(crate) fn verify_source_operand_at(
        &self, argv: &[String], cwd: &std::path::Path,
    ) -> Result<(), &'static str> {
        use codex_utils_absolute_path::AbsolutePathBuf;
        let cwd = AbsolutePathBuf::from_absolute_path_checked(cwd)
            .map_err(|_| "validation working directory unavailable")?;
        // Closed syntax receipts bind one literal source operand. Equal argv
        // alone cannot match relative operands launched from different directories.
        let [binary, _, operand] = argv else {
            return Err("receipt has no supported source operand binding");
        };
        let source = AbsolutePathBuf::resolve_literal_path_against_base(
            std::path::Path::new(operand), cwd,
        );
        if source.as_path() == std::path::Path::new(binary) || !self.input_fingerprints.contains_key(source.as_path()) {
            return Err("receipt source does not match the criterion; use an absolute operand for a different working directory");
        }
        Ok(())
    }

    pub async fn verify_current(
        &self, argv: &[String], criterion_cwd: &std::path::Path, repository: &std::path::Path,
        sandbox: Option<&codex_file_system::FileSystemSandboxContext>,
    ) -> Result<(), &'static str> {
        self.verify_current_in_observation(
            argv, criterion_cwd, repository, sandbox, &mut NativeInputFingerprints::new(),
        ).await
    }

    /// A fresh fingerprint per input within one assessment observation. The
    /// caller never shares this across observations, roots, or sandboxes.
    pub(crate) async fn verify_current_in_observation(
        &self, argv: &[String], criterion_cwd: &std::path::Path, repository: &std::path::Path,
        sandbox: Option<&codex_file_system::FileSystemSandboxContext>,
        fingerprints: &mut NativeInputFingerprints,
    ) -> Result<(), &'static str> {
        use codex_file_system::ExecutorFileSystem;
        use codex_utils_absolute_path::AbsolutePathBuf;
        use codex_utils_path_uri::PathUri;
        if !self.is_success(&self.call_id) || self.argv != argv {
            return Err("successful native receipt does not match the required command");
        }
        self.verify_source_operand_at(argv, criterion_cwd)?;
        let binary = std::path::Path::new(&self.argv[0]);
        if !binary.is_absolute() || self.input_fingerprints.len() < 2
            || self.input_fingerprints.len() > 256 || !self.input_fingerprints.contains_key(binary)
        {
            return Err("receipt has no complete native binary and source input binding");
        }
        let repository = AbsolutePathBuf::from_absolute_path_checked(repository)
            .map_err(|_| "repository identity unavailable")?;
        let fs = codex_exec_server::LocalFileSystem::default();
        let mut remaining = 256 * 1024 * 1024u64;
        for (path, expected) in &self.input_fingerprints {
            let native = AbsolutePathBuf::from_absolute_path_checked(path)
                .map_err(|_| "invalid bound input path")?;
            let uri = PathUri::from_abs_path(&native);
            let canonical = fs.canonicalize(&uri, sandbox).await.ok()
                .and_then(|value| value.to_abs_path().ok()).ok_or("bound input unavailable")?;
            if canonical != native || (path != binary && !canonical.as_path().starts_with(repository.as_path())) {
                return Err("bound input no longer identifies the applicable repository or binary");
            }
            let limit = remaining.min(128 * 1024 * 1024);
            let (fingerprint, bytes) = if let Some((fingerprint, bytes)) = fingerprints.get(path) {
                (fingerprint.clone(), *bytes)
            } else {
                if !fs.get_metadata(&uri, sandbox).await.is_ok_and(|meta| meta.is_file && meta.size <= limit) {
                    return Err("bound input unavailable or exceeds receipt verification bounds");
                }
                let digest = fs.checksum_file(&uri, false, sandbox).await.ok().flatten()
                    .filter(|digest| digest.file_bytes <= limit).ok_or("bound input unavailable or changed while reading")?;
                if fs.canonicalize(&uri, sandbox).await.ok().and_then(|value| value.to_abs_path().ok()).as_ref() != Some(&canonical) {
                    return Err(Self::REVISION_MISMATCH);
                }
                let fingerprint = Self::input_fingerprint(&digest);
                fingerprints.insert(path.clone(), (fingerprint.clone(), digest.file_bytes));
                (fingerprint, digest.file_bytes)
            };
            if bytes > limit || fingerprint != *expected {
                return Err(Self::REVISION_MISMATCH);
            }
            remaining -= bytes;
        }
        Ok(())
    }

    pub fn input_fingerprint(digest: &codex_file_system::FileDigest) -> String {
        use sha2::Digest;
        let identity = serde_json::json!([digest.sha256, digest.revision]).to_string();
        hex::encode(sha2::Sha256::digest(identity.as_bytes()))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationCallStatus {
    Running,
    Succeeded,
    Failed,
    NotExecuted,
    Cancelled,
}

impl ValidationCallStatus {
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }

    pub fn is_success(self) -> bool {
        self == Self::Succeeded
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationCall {
    pub call_id: String,
    pub attempt_id: AttemptId,
    pub command_summary: String,
    #[serde(default)]
    pub evidence: ValidationEvidence,
    pub status: ValidationCallStatus,
    pub recorded_at: DateTime<Utc>,
}

impl ValidationCall {
    /// Producer-verified evidence kind, never inferred from a criterion's claim.
    pub fn verified_evidence_kind(&self) -> Option<CriterionEvidenceKind> {
        crate::local::verified_evidence_kind(self)
    }
}

/// Host-only preparation for a complete local source read. It is not proof
/// until the producer finishes. It does not verify workspace freshness.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceInspectionStart {
    /// Canonical acquisition target for recovery; not workspace freshness proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) canonical_path: Option<std::path::PathBuf>,
    pub(crate) attempt_id: AttemptId,
    pub(crate) path: String,
    pub(crate) workspace_id: String,
    pub(crate) epoch: u64,
}

impl SourceInspectionStart {
    pub fn canonical_path(&self) -> Option<&std::path::Path> {
        self.canonical_path.as_deref()
    }
    pub fn matches_attempt(&self, attempt_id: AttemptId) -> bool {
        self.attempt_id == attempt_id
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceInspectionResult {
    pub version: u8,
    pub kind: String,
    pub call_id: String,
    pub path: String,
    pub source_sha256: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationEvidence {
    #[serde(default)]
    pub start_epoch: u64,
    #[serde(default)]
    pub end_epoch: Option<u64>,
    #[serde(default)]
    pub retained_output_ref: Option<String>,
    #[serde(default)]
    pub output_summary: Option<String>,
    #[serde(default)]
    pub validation_result: Option<serde_json::Value>,
    #[serde(default)]
    pub lease_expires_at: Option<DateTime<Utc>>,
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum CriterionEvidenceKind {
        /// A successful recorded execution; does not imply a test or runtime boundary passed.
        ValidationExecution => "validation_execution",
        /// The native file reader delivered a complete, hash-bound source snapshot
        /// without establishing semantic inspection, correctness, or freshness.
        /// The persisted variant name is retained for compatibility.
        SourceInspection => "source_inspection",
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionEvidenceRef {
    pub call_id: String,
    pub workspace_id: String,
    pub evidence_epoch: u64,
    pub kind: CriterionEvidenceKind,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CriterionAssessment {
    pub criterion_id: String,
    pub satisfied: bool,
    pub reason: String,
}

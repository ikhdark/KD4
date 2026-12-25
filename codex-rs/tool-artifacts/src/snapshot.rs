//! Read and audit authenticated snapshots, command pages and cached selections.
pub(super) mod authentication;
mod command_page;
pub(crate) mod page_window;
mod reference_audit;
pub(super) mod selection;

use codex_protocol::artifact::script_pages::serialized_len;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;

use tokio_util::sync::CancellationToken;

use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;
use crate::HistoricalAuthenticity;
use crate::LOGICAL_ARTIFACT_METADATA_VERSION;
use crate::LogicalArtifactMetadata;
use crate::RECOVERY_SELECTION_CANCELLED;
use crate::ReadToolOutputError;
use crate::ReadToolOutputResult;
use crate::ToolOutputArtifactId;
use crate::ToolOutputSelector;
use crate::bounded_page_selectors;
use crate::check_selection_cancelled;
use crate::selective_json;
use crate::structured;
use crate::canonical::retention::{
    observe_canonical_retention, read_with_canonical_retention_failure,
};
use crate::json_pointers::ValidatedJsonPointers;
#[cfg(windows)]
use crate::immutable_snapshot_cache;
use crate::snapshot::authentication::{
    SnapshotReadLimit, load_logical_metadata_with_observation, load_logical_metadata_with_snapshot,
    load_validated_logical_snapshot, load_validated_logical_snapshot_with_limit,
};
use crate::snapshot::selection::select_tool_output_snapshot_indexed;
pub use command_page::RetainedCommandOutputPage;
pub use command_page::read_retained_command_output_page;
pub use reference_audit::audit_tool_output_reference;
pub use reference_audit::find_other_thread_artifact_owner;

/// Host-side exact read for transformations of retained evidence. Reuses the
/// selector reader's identity, confinement, integrity, and writer-lock checks;
/// unlike a model projection it must reject any incomplete source.
pub async fn read_complete_canonical_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadToolOutputError> {
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    let failure = observe_canonical_retention(&path)?;
    tokio::task::spawn_blocking(move || {
        let (metadata, snapshot, _family_lease) = read_with_canonical_retention_failure(
            load_logical_metadata_with_snapshot(&path, id), failure,
            |(metadata, _, _)| metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;
        if metadata.authenticity() != HistoricalAuthenticity::Authenticated
            || !metadata.coverage_complete()
            || metadata.canonical_bytes != metadata.retained_bytes
            || metadata.canonical_bytes > max_bytes as u64
        {
            return Err(ReadToolOutputError::InvalidRange(
                "source artifact is incomplete or exceeds the host transformation limit"
                    .to_string(),
            ));
        }
        snapshot.map_or_else(|| load_validated_logical_snapshot(&path, &metadata), Ok)
    })
    .await
    .map_err(ReadToolOutputError::read_failed)?
}

pub async fn read_tool_output_selectors_with_ceiling_and_reuse(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, bool), ReadToolOutputError> {
    let snapshot = load_tool_output_snapshot(codex_home, thread_id, artifact_id).await?;
    let result = snapshot.select(selectors, token_ceiling).await?;
    Ok((result, false))
}

impl ToolOutputSnapshot {
    /// Original byte identity, independent of capture completeness or freshness.
    pub fn authenticity(&self) -> HistoricalAuthenticity {
        self.metadata.authenticity()
    }

    pub fn historical_authenticity(&self) -> &'static str {
        self.authenticity().as_str()
    }

    pub fn page_selectors(
        &self,
        start: u64,
        end: u64,
        token_ceiling: usize,
    ) -> Vec<ToolOutputSelector> {
        bounded_page_selectors(
            &self.metadata.artifact_id,
            &self.bytes,
            start,
            end,
            token_ceiling,
        )
    }

    pub async fn select(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes(selectors, token_ceiling, usize::MAX)
            .await
    }

    /// `source_bytes` is the caller's max_bytes budget. Structured pages are
    /// shortened to its remainder after earlier results' in-order charges.
    pub async fn select_within_source_bytes(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes_cancellable(selectors, token_ceiling, source_bytes, None).await
    }

    pub(super) async fn select_within_source_bytes_cancellable(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
        cancellation: Option<CancellationToken>,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        check_selection_cancelled(cancellation.as_ref())?;
        let snapshot = Arc::clone(self);
        let observer = codex_protocol::timing::observations::structural::StructuralObserver::current();
        tokio::task::spawn_blocking(move || observer.enter(|| {
            let cancellation = cancellation.as_ref();
            check_selection_cancelled(cancellation)?;
            // Loading the snapshot rechecks custody/access and authenticates
            // its bytes (or a live OS-enforced immutable lease) before this
            // pure cache is reachable. Confine it to that observation: metadata
            // and structural indexes cannot change beneath a cached selection.
            // Cheap byte/line reads and unknown/incomplete sources execute normally.
            let key = (snapshot.authenticity() == HistoricalAuthenticity::Authenticated
                && snapshot.metadata.complete && snapshot.metadata.capture_complete
                && selectors.iter().any(|selector| matches!(selector,
                    ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. }
                    | ToolOutputSelector::JsonPointer { .. } | ToolOutputSelector::Section { .. })))
                .then(|| ExactReuseKey {
                    operation: "artifact.selection.v1", inputs: selectors.clone(),
                    source_revision: (snapshot.metadata.artifact_id.clone(), snapshot.metadata.canonical_sha256.clone()),
                    backend: "authenticated_snapshot", configuration: (token_ceiling, source_bytes),
                });
            if let Some(result) = key.as_ref().and_then(|key| snapshot.selections.get(key)) {
                return Ok((*result).clone());
            }
            // Derive missing lexical addresses once per authenticated recovery
            // transaction, regardless of how the snapshot was first selected.
            let targeted;
            let pointers = if selectors
                .iter()
                .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
            {
                if snapshot.bytes.len() <= crate::json_pointers::MAX_FULL_JSON_INDEX_BYTES {
                    Some(snapshot.indexed_metadata.get_or_init(|| {
                        ValidatedJsonPointers::new(&snapshot.metadata, &snapshot.bytes)
                    }))
                } else {
                    targeted = ValidatedJsonPointers::for_selectors_cancellable(
                        &snapshot.metadata, &snapshot.bytes, &selectors, cancellation,
                        Some(&snapshot.json_syntax),
                    );
                    Some(&targeted)
                }
            } else {
                None
            };
            let result = select_tool_output_snapshot_indexed(
                (&snapshot.metadata, &snapshot.bytes),
                selectors,
                token_ceiling,
                pointers,
                source_bytes,
                (snapshot.authenticity() == HistoricalAuthenticity::Authenticated).then_some(&snapshot.structured_rows),
                cancellation,
            )?;
            check_selection_cancelled(cancellation)?;
            if let Some(key) = key && result.complete
                && let Ok(bytes) = serialized_len(&result)
                && bytes <= 256 * 1024
            {
                let charge = bytes + serialized_len(&key.inputs).unwrap_or(0);
                snapshot.selections.insert(key, Arc::new(result.clone()), charge);
            }
            Ok(result)
        }))
        .await
        .map_err(|err| ReadToolOutputError::Io(format!("failed to select artifact: {err}")))?
    }
}

pub async fn load_tool_output_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(codex_home, thread_id, artifact_id, None).await
}

pub async fn load_tool_output_snapshot_cancellable(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    cancellation: &CancellationToken,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(
        codex_home,
        thread_id,
        artifact_id,
        Some(SnapshotReadLimit {
            max_bytes: usize::MAX,
            cancellation: cancellation.clone(),
            cancelled_message: RECOVERY_SELECTION_CANCELLED,
            oversized_message: "recovery source exceeds addressable memory",
        }),
    )
    .await
}

pub(super) async fn load_tool_output_snapshot_with_limit(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    read_limit: Option<SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    if let Some(limit) = &read_limit {
        limit.check_cancelled()?;
    }
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    tokio::task::spawn_blocking(move || {
        let read_limit = read_limit.as_ref();
        if let Some(limit) = read_limit {
            limit.check_cancelled()?;
        }
        // Capabilities are published before a possibly stalled writer creates
        // its metadata file. Consult custody before interpreting a missing file
        // as expiry; no disk or cache lock is held under this registry guard.
        let failure = observe_canonical_retention(&path)?;
        #[cfg(windows)]
        let snapshot = immutable_snapshot_cache::shared().load_with_metadata(&path, id, |metadata| {
            load_tool_output_snapshot_with_observation(&path, id, metadata, read_limit)
        });
        #[cfg(not(windows))]
        let snapshot = load_tool_output_snapshot_with_observation(&path, id, None, read_limit);
        let snapshot = read_with_canonical_retention_failure(snapshot, failure,
            |snapshot| snapshot.metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;

        if let Some(limit) = read_limit {
            // A Windows lease hit skips the cold loader entirely.
            limit.check_cancelled()?;
            limit.check_size(snapshot.bytes.len() as u64)?;
        }
        Ok(snapshot)
    })
    .await
    .map_err(ReadToolOutputError::read_failed)?
}

fn load_tool_output_snapshot_with_observation(
    path: &Path,
    id: ToolOutputArtifactId,
    protected_metadata: Option<LogicalArtifactMetadata>,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    let (metadata, snapshot, _family_lease) =
        load_logical_metadata_with_observation(path, id, protected_metadata, read_limit)?;
    let bytes = match snapshot {
        Some(bytes) => bytes,
        None => load_validated_logical_snapshot_with_limit(path, &metadata, read_limit)?,
    };
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
    }
    Ok(Arc::new(ToolOutputSnapshot {
        metadata,
        bytes,
        indexed_metadata: OnceLock::new(),
        json_syntax: selective_json::SnapshotJsonSyntax::default(),
        structured_rows: structured::SnapshotRows::default(),
        selections: ExactResultCache::new(4, 1024 * 1024),
    }))
}

/// One authenticated immutable observation. Cross-call reuse is permitted only
/// while an OS-enforced lease pins the complete family and its namespace;
/// ordinary mutable artifacts are authenticated anew on every call.
type SnapshotSelectionKey = ExactReuseKey<Vec<ToolOutputSelector>, (String, String), &'static str, (usize, usize)>;

pub struct ToolOutputSnapshot {
    pub(crate) metadata: LogicalArtifactMetadata,
    pub(crate) bytes: Vec<u8>,
    indexed_metadata: OnceLock<ValidatedJsonPointers>,
    json_syntax: selective_json::SnapshotJsonSyntax,
    structured_rows: structured::SnapshotRows,
    selections: ExactResultCache<SnapshotSelectionKey, ReadToolOutputResult>,
}

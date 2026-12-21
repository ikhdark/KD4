//! Typed, durable coordination state for MultiAgentV2 assignments.
//!
//! The store owns a private SQLite database and task capsules below the
//! configured Codex home. [`codex_state::StateRuntime`] supplies that home;
//! `codex-state` also owns shared SQLite connection setup, while remaining
//! independent of coordination types and task-store migrations.
//!
//! KD4 builds this crate only on Windows, where it uses native path identity
//! and confined file handles for scope and write authorization.

#[cfg(not(windows))]
compile_error!("codex-agent-task-store is supported only on Windows");

mod error;
mod id;
mod local;
mod migrations;
mod model;
mod scope;
mod home_registry;
mod write_contract;
pub use write_contract::{WriteProhibition, SourceWriteOperation,
    SourceManifest, authorize_source_write, capture_source_manifest, dispatch_manifest,
    normalize_write_prohibitions, normalize_absolute_source_path, require_write_contract};

pub use error::StoreError;
pub use error::StoreResult;
pub use id::AssignmentId;
pub use id::AttemptId;
pub use id::MutationEventId;
pub use id::WakeEventId;
pub use local::AgentPartialResult;
pub use local::DeferredHostCompletionWake;
pub use local::AcceptanceObservation;
pub use local::AcceptanceReadiness;
pub use local::AcceptanceSubscription;
pub use local::AcceptanceTarget;
pub use local::DependencyReadiness;
pub use local::DependencySubscription;
pub use local::PlanWorkerProofTarget;
pub use local::VerifiedPlanWorkerProof;
pub use local::{EditIntent, EditIntentRegion, EditIntentRequest, EditIntentWarning};
pub use local::LocalAgentTaskStore;
pub use local::{FollowupCoverage, FollowupSettlement, FollowupStatus};
pub use local::PartialResultDraft;
pub use local::PartialResultSource;
pub use local::PartialResultStatus;
pub use local::WorkerFinding;
pub use local::PendingTerminalOutcome;
pub use local::TaskStoreFuture;
pub use model::*;
pub use scope::RepoScope;
pub use scope::normalize_repo_path;
pub use scope::normalize_repo_scopes;
pub use scope::repo_path_identity_keys;
pub use scope::repository_lineage_id;
pub use scope::repository_workspace_id;


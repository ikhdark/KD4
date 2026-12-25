//! Completion obligations for exact native patch mutations.
//!
//! Tracked patches journal admission before mutation. A coverage-only
//! record does not prove mutation. An exact empty native delta is no effect; a successful command,
//! model-facing note, or incomplete delta is not reconciliation proof. A
//! settled proof covers only recorded endpoint bytes and the operation-local
//! static scope recognized by the inventory, never external/dynamic consumers.
//! Once a mutation is receipted in native custody, readback can be retried
//! against that same receipt; matching bytes alone cannot prove an
//! unreceipted mutation.
//! Interrupted or uncertain mutations retain their obligations. Final
//! reconciliation follows authenticated endpoint chains over successive moves
//! or removals, and checks supported relative locators of moved consumers from
//! their new directory. Current readback and any applicable runtime proof
//! are required to settle evidence. Unresolved evidence is diagnostic; it
//! does not prevent publication of the candidate response.

mod admission;
mod probes;
mod readback;

pub(crate) use admission::Admission;
pub(super) use admission::Preparation;
pub(super) use admission::prepare;
pub(super) use admission::register;

use readback::current;
use readback::exact_absence;
use readback::is_windows_reparse;
use readback::observe;

pub(crate) use probes::Probe;
pub(crate) use probes::begin_probe;

use codex_verification::reconciliation::{Contract, Revision as Hash};
use sha2::{Digest, Sha256};

use super::CoverageGap;
use super::inventory;
use super::inventory::Kind;
use super::inventory::Transition;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
pub(crate) use journal::restore;
pub(super) use journal::record_gap;
pub(super) use layout_contract::MANIFEST;
use journal::MAX_RECORD_BYTES;
use journal::QueuedReceipt;
use journal::State;
use journal::TurnLedger;
use journal::flush_receipts;
use journal::persist;
use journal::publish_custody;
use journal::restore_result;
use layout_contract::MAX_CHANGES;
use layout_contract::Manifest;
use layout_contract::read_manifest;
use pending_evidence::Endpoint;
use pending_evidence::Entry;
use pending_evidence::Intent;
use pending_evidence::Observations;
use pending_evidence::Operation;
use pending_evidence::Proof;
use pending_evidence::Record;
use pending_evidence::Reference;
use pending_evidence::ReferenceKind;
use pending_evidence::proof_identity;

mod recovery;
mod rust_restoration;
mod journal;
mod layout_contract;
mod pending_evidence;

const RECEIPT_STILL_QUEUED: &str =
    "queued managed-patch receipt could not be persisted; retry after storage is available";

const MAX_PENDING: usize = 128;
const MAX_ENDPOINTS: usize = 4 * super::FILE_LIMIT;

pub(super) const fn managed(_turn: &TurnContext) -> bool {
    // Match the Windows publication boundary; changing an unrelated feature
    // profile must never suppress the associated completion obligations.
    cfg!(windows)
}

fn hash(text: Option<&str>) -> Option<Hash> {
    text.map(|text| Sha256::digest(text.as_bytes()).into())
}

async fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::time::timeout(super::NATIVE_DEADLINE, async move {
        let permit = super::RECONCILIATION_SLOTS.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        }).await.ok()
    }).await.ok().flatten()
}

fn can_read(turn: &TurnContext) -> bool {
    turn.file_system_sandbox_policy().has_full_disk_read_access()
        && !matches!(turn.permission_profile(), codex_protocol::models::PermissionProfile::External { .. })
}

/// Final producer-side checkpoint, after any effectful completion hooks and
/// immediately before the success candidate is eligible for publication.
pub(crate) async fn settle_completion(session: &Session, turn: &TurnContext) -> Option<String> {
    if let Err(error) = restore_result(session, turn).await {
        tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not load managed-patch evidence");
        return Some(format!("durable managed-patch evidence could not be recovered: {error}"));
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, observation_version, entries, observed) = {
        let mut journal = state.0.publication().await;
        if let Err(error) = flush_receipts(session, &state.0, &mut journal.queued).await {
            tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not retry managed-patch evidence persistence");
            return Some(RECEIPT_STILL_QUEUED.into());
        }
        let pending = state.0.pending();
        if let Some(error) = &pending.history_error {
            return Some(error.clone());
        }
        if pending.entries.is_empty() {
            return None;
        }
        if !can_read(turn) {
            return Some("the selected policy does not admit current managed-patch reconciliation".into());
        }
        (pending.version, pending.observation_version, pending.entries.clone(), pending.observed.clone())
    };
    let (entries, plans) = match bounded(move || {
        let plans = rust_restoration::plans(&entries);
        (entries, plans)
    }).await {
        Some(inputs) => inputs,
        None => return Some("mandatory restoration analysis did not finish within its native bound".into()),
    };
    let restoration = rust_restoration::capture(plans).await;
    let result = bounded(move || current(entries, observed, restoration)).await;
    let _journal = state.0.publication().await;
    {
        let pending = state.0.pending();
        if pending.version != version || pending.observation_version != observation_version {
            return Some("managed-patch inputs or diagnostic observations changed during readback".into());
        }
    }
    match result {
        Some(Ok(record)) => {
            if let Err(error) = persist(session, &record).await {
                tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "managed-patch closure could not be persisted");
                return Some("managed-patch closure could not be persisted".into());
            }
            state.0.pending().apply(record);
            None
        }
        Some(Err(issues)) => Some(issues.join("\n- ")),
        None => Some("mandatory managed-patch reconciliation did not finish within its native bound".into()),
    }
}

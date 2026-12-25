//! Owns persisting patch evidence so that it survives an interruption.

use std::io;
use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionDiagnosticsItem;
use uuid::Uuid;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::managed;
use super::pending_evidence::Pending;
use super::pending_evidence::Record;
use super::recovery;
use super::super::CoverageGap;

const RECORD_KEY: &str = "managed_patch_reconciliation_v1";

pub(super) const MAX_RECORD_BYTES: usize = 512 * 1024;

pub(super) struct State {
    loaded: tokio::sync::OnceCell<()>,
    publication: tokio::sync::Semaphore,
    journal: Mutex<Vec<QueuedReceipt>>,
    pending: Mutex<Pending>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            loaded: Default::default(),
            publication: tokio::sync::Semaphore::new(1),
            journal: Default::default(),
            pending: Default::default(),
        }
    }
}

// Return unflushed receipts on error or cancellation before the next
// publication takes custody. No data lock spans a storage operation.
pub(super) struct Publication<'a> {
    state: &'a State,
    pub(super) queued: Vec<QueuedReceipt>,
    _turn: tokio::sync::SemaphorePermit<'a>,
}

impl State {
    pub(super) async fn publication(&self) -> Publication<'_> {
        let Ok(turn) = self.publication.acquire().await else {
            unreachable!("journal publication never closes");
        };
        let mut journal = self.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Publication { state: self, queued: std::mem::take(&mut *journal), _turn: turn }
    }
}

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        let mut journal = self.state.journal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *journal = std::mem::take(&mut self.queued);
    }
}

impl State {
    pub(super) fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub(super) struct TurnLedger(pub(super) Arc<State>);

/// Read existing, model-invisible rollout evidence once per live session.
/// The live state is shared across turns; durable Begin rows survive process
/// interruption, and only exact, matching settlement records can retire them.
pub(crate) async fn restore(session: &Session, turn: &TurnContext) {
    if let Err(error) = restore_result(session, turn).await {
        tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not load managed-patch evidence");
    }
}

pub(super) async fn restore_result(session: &Session, turn: &TurnContext) -> io::Result<()> {
    if !managed(turn) { return Ok(()); }
    let state = session.session_extension_data().get_or_init(State::default);
    turn.extension_data.get_or_init(|| TurnLedger(Arc::clone(&state)));
    state.loaded.get_or_try_init(|| async {
        let thread = session.live_thread();
        // A transient persist/load error does not initialize the cell or
        // publish partial state. Once read, a malformed row remains blocking.
        let _journal = state.publication().await;
        thread.persist().await.map_err(io::Error::other)?;
        let history = thread.load_history(false).await.map_err(io::Error::other)?;
        let mut pending = state.pending();
        for item in history.items {
            let RolloutItem::SessionDiagnostics(item) = item else { continue; };
            if item.thread_id != session.thread_id { continue; }
            for mut observation in item.observations {
                let Some(record) = observation.as_object_mut()
                    .and_then(|object| object.remove(RECORD_KEY))
                    else { continue; };
                match serde_json::from_value(record) {
                    Ok(record) => pending.apply(record),
                    Err(_) => pending.history_error = Some(
                        "a durable managed-patch evidence row could not be decoded".into()
                    ),
                }
            }
        }
        Ok::<(), io::Error>(())
    }).await?;
    let mut journal = state.publication().await;
    flush_receipts(session, &state, &mut journal.queued).await?;
    recover_custody(session, turn, &state, &mut journal.queued).await
}

pub(super) async fn persist(session: &Session, record: &Record) -> io::Result<()> {
    let record = serde_json::to_value(record).map_err(io::Error::other)?;
    let mut observation = serde_json::Map::new();
    observation.insert(RECORD_KEY.into(), record);
    let observation = serde_json::Value::Object(observation);
    if serde_json::to_vec(&observation).map_err(io::Error::other)?.len() > MAX_RECORD_BYTES {
        return Err(io::Error::other("managed-patch evidence exceeds its bound"));
    }
    session.persist_rollout_items_then_sync(&[RolloutItem::SessionDiagnostics(
        SessionDiagnosticsItem {
            schema_version: 1,
            thread_id: session.thread_id,
            startup_id: Uuid::new_v4(),
            first_observation_index: 0,
            observations: vec![observation],
            runtime_journal: None,
        },
    )]).await
}

/// An independent bounded record for failed admission or a gap found
/// after native custody was sealed. Never mutate the sealed intent.
pub(in crate::tools::source_path_repair) async fn record_gap(
    ctx: &super::super::ToolCtx, id: Option<Uuid>, gap: CoverageGap,
) -> io::Result<()> {
    let state = ctx.session.session_extension_data().get_or_init(State::default);
    let mut journal = state.publication().await;
    let operation_id = ctx.call_id[..ctx.call_id.floor_char_boundary(512)].to_owned();
    let record = Record::CoverageGap { id, operation_id, gap };
    journal.queued.push(QueuedReceipt { record, custody: None, custody_synced: true });
    flush_receipts(ctx.session.as_ref(), &state, &mut journal.queued).await
}

pub(super) struct QueuedReceipt {
    pub(super) record: Record,
    pub(super) custody: Option<recovery::Custody>,
    pub(super) custody_synced: bool,
}

pub(super) async fn publish_custody(custody: recovery::Custody, record: Record) -> io::Result<()> {
    tokio::task::spawn_blocking(move || custody.publish(record))
        .await.map_err(io::Error::other)?
}

// Caller holds the journal lock. A failed flush may already have been
// durable; retry only the same receipt, never the native mutation.
pub(super) async fn flush_receipts(session: &Session, state: &State, queued: &mut Vec<QueuedReceipt>) -> io::Result<()> {
    while let Some(receipt) = queued.first_mut() {
        if !receipt.custody_synced && let Some(custody) = &receipt.custody {
            publish_custody(custody.clone(), receipt.record.clone()).await?;
            receipt.custody_synced = true;
        }
        persist(session, &receipt.record).await?;
        let receipt = queued.remove(0);
        state.pending().apply(receipt.record.clone());
        if let Some(custody) = receipt.custody {
            let record = receipt.record;
            if let Err(error) = tokio::task::spawn_blocking(move || custody.retire(record))
                .await.map_err(io::Error::other).and_then(|result| result)
            {
                tracing::warn!(target: "codex_core::tools::handlers::source_path_repair::completion", %error, "could not retire projected managed-patch custody");
            }
        }
    }
    Ok(())
}

async fn recover_custody(
    session: &Session, turn: &TurnContext, state: &State, queued: &mut Vec<QueuedReceipt>,
) -> io::Result<()> {
    let candidates = {
        let pending = state.pending();
        if pending.history_error.is_some() { return Ok(()); }
        pending.entries.iter().filter(|entry| {
            entry.intent.durable_custody && entry.proof.is_none() && entry.diagnostics.is_empty()
        }).map(|entry| recovery::Custody::new(
            &turn.config.codex_home, session.thread_id.to_string(), entry.id, &entry.intent,
        ).map(|custody| (entry.id, custody))).collect::<io::Result<Vec<_>>>()?
    };
    if candidates.is_empty() { return Ok(()); }
    let (receipts, recovery_error) = tokio::task::spawn_blocking(move || {
        let mut receipts = Vec::new();
        let mut recovery_error = None;
        for (id, custody) in candidates {
            match custody.load() {
                Ok(Some(record)) => receipts.push(QueuedReceipt {
                    record, custody: Some(custody), custody_synced: true,
                }),
                Ok(None) => {},  // A live owner or a crash before receipt publication.
                Err(cause) => {
                    recovery_error.get_or_insert_with(|| io::Error::new(cause.kind(), format!("managed patch {id}: {cause}")));
                }
            }
        }
        (receipts, recovery_error)
    }).await.map_err(io::Error::other)?;
    queued.extend(receipts);
    flush_receipts(session, state, queued).await?;
    recovery_error.map_or(Ok(()), Err)
}

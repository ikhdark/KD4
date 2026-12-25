use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::{InterAgentCommunication, RolloutItem};
use codex_protocol::{ResponseItemId, ThreadId};
use codex_thread_store::LiveThread;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::agent::task_coordinator::TypedFollowupAttempt;

use super::session::SessionStorageOwnership;

pub(crate) const TOOL_MESSAGE_ID_PREFIX: &str = "agent-message-";
const RECEIVER_IDENTITY_CHANGED: &str = "durable mailbox receiver rollout identity changed";
const HISTORY_BACKFILL_FAILED: &str = "mailbox history backfill failed; using receiver rollout";
const MAILBOX_PATH_HAS_NO_PARENT: &str = "mailbox path has no parent";

// Includes the bounded live mailbox, the transferred prefix, and dedup IDs for
// coalesced progress. Refuse new work rather than evict unrecorded envelopes.
const MAX_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
const STALE_FOLLOWUP_RECORD: &str = "mailbox_stale_followup_ids";
const STALE_FOLLOWUP_BATCH: usize = 128;
// Receiver-durable identities a failed index write may leave unpublished
// before the index stops answering and lookups read the receiver rollout.
const MAX_HISTORY_INDEX_DEBT: usize = 1024;
// Consecutive failed index writes tolerated before the index stops answering.
// Each attempt runs under the mailbox lock and may wait out the store's busy
// timeout, so a store that keeps failing must not be retried on every message.
const MAX_HISTORY_INDEX_WRITE_FAILURES: u8 = 3;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MailboxSnapshot {
    generation: Uuid,
    pub(super) pending: Vec<InterAgentCommunication>,
    pub(super) superseded: VecDeque<ResponseItemId>,
    // Host-only metadata; the pending envelope retains its existing wire shape.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(super) typed_followups: HashMap<ResponseItemId, TypedFollowupAttempt>,
    // Non-model terminal dispositions are also exact retry fences.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub(super) stale_followups: HashSet<ResponseItemId>,
}

impl Default for MailboxSnapshot {
    fn default() -> Self {
        Self {
            generation: Uuid::nil(),
            pending: Vec::new(),
            superseded: VecDeque::new(),
            typed_followups: HashMap::new(),
            stale_followups: HashSet::new(),
        }
    }
}

pub(super) enum MailboxSaveOutcome {
    Durable,
    InstalledWithoutParentSync(io::Error),
}

pub(super) struct MailboxStorage {
    home: PathBuf,
    id: ThreadId,
    owner: Weak<SessionStorageOwnership>,
    history_index: Option<Arc<codex_state::StateRuntime>>,
    // Identities durable in the receiver rollout that the index has not
    // accepted yet. While the index answers, a lookup consults these first:
    // the index alone is incomplete until a later write publishes them.
    history_index_debt: HashSet<String>,
    history_index_write_failures: u8,
    rollout_path: PathBuf,
    unmaterialized_rollout: Option<LiveThread>,
    parent_sync_pending: bool,
    // IDs whose receiver-history durability barrier passed. Carry removals
    // across failed writes without giving the envelopes live delivery again.
    reclamation_debt: HashSet<ResponseItemId>,
    pub(super) snapshot: MailboxSnapshot,
}

#[derive(Default)]
pub(super) struct MailboxRolloutFacts {
    pub(super) recorded: HashSet<ResponseItemId>,
    // Only one matching native response item with a stamped receiver turn
    // can confirm typed coverage. Legacy or ambiguous records cannot.
    pub(super) typed_turns: HashMap<ResponseItemId, Option<String>>,
}

fn recorded_mail_identity(
    item: &RolloutItem,
) -> Option<(&ResponseItemId, &str, &str, Option<&str>)> {
    match item {
        RolloutItem::ResponseItem(response @ ResponseItem::AgentMessage {
            id: Some(id), author, recipient, ..
        }) => Some((id, author.as_str(), recipient.as_str(), response.turn_id())),
        _ => None,
    }
}

fn stale_followup_ids(item: &RolloutItem, thread_id: ThreadId) -> io::Result<Vec<ResponseItemId>> {
    let RolloutItem::SessionDiagnostics(row) = item else {
        return Ok(Vec::new());
    };
    // Forks may copy diagnostics, but cannot inherit another receiver's retry fences.
    if row.thread_id != thread_id {
        return Ok(Vec::new());
    }
    let mut fields = row.observations.iter().filter_map(|value| value.get(STALE_FOLLOWUP_RECORD));
    let Some(ids) = fields.next() else {
        return Ok(Vec::new());
    };
    if row.schema_version != 1 || fields.next().is_some()
        || ids.as_array().is_none_or(|ids| ids.is_empty() || ids.len() > STALE_FOLLOWUP_BATCH)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid stale follow-up rollout record"));
    }
    serde_json::from_value(ids.clone()).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

impl MailboxStorage {
    pub(super) async fn load(
        home: PathBuf,
        id: ThreadId,
        owner: &Arc<SessionStorageOwnership>,
        history_index: Option<Arc<codex_state::StateRuntime>>,
        rollout: &LiveThread,
        rollout_path: &Path,
        needs_materialization: bool,
    ) -> io::Result<Self> {
        let path = codex_thread_store::thread_mailbox_path(&home, id);
        let snapshot = tokio::task::spawn_blocking(move || read_snapshot(&path))
            .await
            .map_err(io::Error::other)??;
        Ok(Self {
            home,
            id,
            owner: Arc::downgrade(owner),
            history_index,
            history_index_debt: HashSet::new(),
            history_index_write_failures: 0,
            rollout_path: rollout_path.to_path_buf(),
            unmaterialized_rollout: needs_materialization.then(|| rollout.clone()),
            // The installed name may have survived a process exit after an
            // unconfirmed parent sync. Fence the first duplicate ACK, too.
            parent_sync_pending: !snapshot.generation.is_nil(),
            reclamation_debt: HashSet::new(),
            snapshot,
        })
    }

    pub(super) fn same_generation(&self, other: &Self) -> bool {
        self.snapshot.generation == other.snapshot.generation
    }

    pub(super) fn defer_reclamation(&mut self, id: &ResponseItemId) {
        if self.snapshot.pending.iter().any(|mail| mail.id.as_ref() == Some(id)) {
            self.reclamation_debt.insert(id.clone());
        }
    }

    pub(super) fn has_reclamation_debt(&self) -> bool {
        !self.reclamation_debt.is_empty()
    }

    pub(super) fn reclamation_is_deferred(&self, id: &ResponseItemId) -> bool {
        self.reclamation_debt.contains(id)
    }

    pub(super) fn snapshot_for_update(&self) -> MailboxSnapshot {
        let mut next = self.snapshot.clone();
        if self.has_reclamation_debt() {
            next.pending.retain(|mail| {
                !mail.id.as_ref().is_some_and(|id| self.reclamation_debt.contains(id))
            });
            next.typed_followups.retain(|id, _| !self.reclamation_debt.contains(id));
        }
        next
    }

    pub(super) async fn has_terminal_identity(&self, id: &ResponseItemId) -> io::Result<bool> {
        if self.snapshot.stale_followups.contains(id) {
            return Ok(true);
        }
        if let Some(index) = &self.history_index {
            if self.history_index_debt.contains(id.as_str()) {
                return Ok(true);
            }
            match index.mailbox_history_contains(self.id, id.as_str()).await {
                Ok(found) => return Ok(found),
                Err(error) => tracing::warn!(%error, "mailbox history lookup failed; reading receiver rollout"),
            }
        }
        if self.snapshot.generation.is_nil() {
            // A new mailbox has not materialized its receiver rollout yet.
            return Ok(false);
        }
        let mut found = false;
        let (thread, errors) = codex_rollout::RolloutRecorder::try_for_each_rollout_item(
            &self.rollout_path,
            |item| std::future::ready((|| {
                found |= recorded_mail_identity(&item).is_some_and(|(key, ..)| key == id)
                    || stale_followup_ids(&item, self.id)?.contains(id);
                Ok(())
            })()),
        ).await?;
        if thread != Some(self.id) {
            return Err(io::Error::other(RECEIVER_IDENTITY_CHANGED));
        }
        if !found && errors != 0 {
            return Err(io::Error::other("mailbox history lookup could not rule out a duplicate"));
        }
        Ok(found)
    }

    pub(super) async fn remember_consumed_identity(&mut self, id: &ResponseItemId) {
        // The caller has already confirmed the receiver item is durable.
        self.index_durable_identities([id.to_string()]).await;
    }

    /// Publish receiver-durable identities together with any the index has
    /// not accepted yet. A failed write retains all of them for the next
    /// write; lookups consult the retained set while the index still answers.
    async fn index_durable_identities(&mut self, ids: impl IntoIterator<Item = String>) {
        let Some(index) = self.history_index.clone() else {
            return;
        };
        self.history_index_debt.extend(ids);
        let unpublished = self.history_index_debt.iter().cloned().collect::<Vec<_>>();
        match index.index_mailbox_history(self.id, &unpublished).await {
            Ok(()) => {
                self.history_index_debt.clear();
                self.history_index_write_failures = 0;
            }
            Err(error)
                if unpublished.len() > MAX_HISTORY_INDEX_DEBT
                    || self.history_index_write_failures + 1 >= MAX_HISTORY_INDEX_WRITE_FAILURES =>
            {
                // An incomplete index must no longer authorize a negative lookup.
                tracing::warn!(%error, "mailbox history index write failed; using receiver rollout");
                self.history_index = None;
                self.history_index_debt.clear();
                self.history_index_write_failures = 0;
            }
            Err(error) => {
                self.history_index_write_failures += 1;
                tracing::warn!(%error, unpublished = unpublished.len(),
                    "mailbox history index write failed; identities retained for the next write");
            }
        }
    }

    /// Settle non-model dispositions in the same durable history as consumed
    /// mail. Indexing comes after the barrier and remains rebuildable from it.
    pub(super) async fn record_stale_followups(
        &mut self,
        rollout: &LiveThread,
        ids: &[ResponseItemId],
    ) -> io::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.confirm_current().await?;
        for ids in ids.chunks(STALE_FOLLOWUP_BATCH) {
            let mut observation = serde_json::Map::new();
            observation.insert(STALE_FOLLOWUP_RECORD.into(), serde_json::to_value(ids)?);
            let row = RolloutItem::SessionDiagnostics(codex_protocol::protocol::SessionDiagnosticsItem {
                schema_version: 1,
                thread_id: self.id,
                startup_id: Uuid::new_v4(),
                first_observation_index: 0,
                observations: vec![serde_json::Value::Object(observation)],
                runtime_journal: None,
            });
            rollout.append_items_ordered(&[row]).await.map_err(io::Error::other)?;
        }
        rollout.flush_durable().await.map_err(io::Error::other)?;
        self.index_durable_identities(ids.iter().map(ToString::to_string)).await;
        tracing::debug!(receiver = %self.id, stale_followup_count = ids.len(),
            "stale follow-up identities committed in receiver rollout");
        Ok(())
    }

    /// Index the actual receiver rollout, not client-supplied resume history.
    /// Reclamation additionally matches the sender and recipient of each staged envelope.
    pub(super) async fn recorded_ids(
        &mut self,
        rollout: &LiveThread,
    ) -> io::Result<MailboxRolloutFacts> {
        let pending: HashMap<_, _> = self.snapshot.pending.iter()
            .filter_map(|mail| mail.id.as_ref().map(|id| (id, mail)))
            .collect();
        let mut facts = MailboxRolloutFacts::default();
        if pending.is_empty() && self.snapshot.generation.is_nil() {
            return Ok(facts);
        }
        if self.history_index.is_some()
            && let Err(error) = rollout.flush_durable().await
        {
            // Never install an index ahead of the receiver file.
            tracing::warn!(%error, "mailbox history index durability barrier failed; using receiver rollout");
            self.history_index = None;
        }
        let thread = self.id;
        let index = self.history_index.as_ref();
        let index_failed = &AtomicBool::new(false);
        let mut batch = Vec::with_capacity(128);
        let mut source_matched = false;
        let (thread_id, errors) = codex_rollout::RolloutRecorder::try_for_each_rollout_item(
            &self.rollout_path,
            |item| {
                let mut prepare = || -> io::Result<Option<Vec<String>>> {
                    if let RolloutItem::SessionMeta(meta) = &item {
                        if meta.meta.id != thread {
                            return Err(io::Error::other(RECEIVER_IDENTITY_CHANGED));
                        }
                        source_matched = true;
                    }
                    let terminal_ids = stale_followup_ids(&item, thread)?;
                    for id in terminal_ids {
                        if pending.contains_key(&id) || self.snapshot.stale_followups.contains(&id) {
                            facts.recorded.insert(id.clone());
                        }
                        if index.is_some() && !index_failed.load(Ordering::Relaxed) {
                            if source_matched {
                                batch.push(id.to_string());
                            } else {
                                index_failed.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    let Some((id, author, recipient, turn_id)) = recorded_mail_identity(&item) else {
                        return Ok((batch.len() >= STALE_FOLLOWUP_BATCH).then(|| {
                            std::mem::replace(&mut batch, Vec::with_capacity(STALE_FOLLOWUP_BATCH))
                        }));
                    };
                    let matches = pending.get(id).is_some_and(|mail| {
                        mail.author.as_str() == author && mail.recipient.as_str() == recipient
                    });
                    if matches {
                        facts.recorded.insert(id.clone());
                    }
                    if self.snapshot.typed_followups.contains_key(id) {
                        facts.typed_turns.entry(id.clone())
                            .and_modify(|turn| *turn = None)
                            .or_insert_with(|| turn_id.filter(|_| matches).map(str::to_owned));
                    }
                    if index.is_some() && !index_failed.load(Ordering::Relaxed) {
                        if !source_matched {
                            // Do not publish a partially authenticated index as complete.
                            index_failed.store(true, Ordering::Relaxed);
                            return Ok(None);
                        }
                        batch.push(id.to_string());
                    }
                    Ok((batch.len() == 128).then(|| {
                        std::mem::replace(&mut batch, Vec::with_capacity(128))
                    }))
                };
                let ready = prepare();
                async move {
                    if let Some(batch) = ready?
                        && let Some(index) = index
                        && let Err(error) = index.index_mailbox_history(thread, &batch).await
                    {
                        tracing::warn!(%error, "{HISTORY_BACKFILL_FAILED}");
                        index_failed.store(true, Ordering::Relaxed);
                    }
                    Ok(())
                }
            },
        ).await?;
        if thread_id != Some(thread) {
            return Err(io::Error::other(RECEIVER_IDENTITY_CHANGED));
        }
        if errors != 0 || index_failed.load(Ordering::Relaxed) {
            self.history_index = None;
        } else if let Some(index) = index
            && let Err(error) = index.index_mailbox_history(thread, &batch).await
        {
            tracing::warn!(%error, "{HISTORY_BACKFILL_FAILED}");
            self.history_index = None;
        }
        Ok(facts)
    }

    pub(super) async fn confirm_current(&mut self) -> io::Result<()> {
        let expected = self.snapshot.generation;
        let parent_sync_pending = self.parent_sync_pending;
        let owner = self.owner.upgrade();
        let home = self.home.clone();
        let id = self.id;
        tokio::task::spawn_blocking(move || {
            let _lease = confirm_current(&home, id, owner.as_ref(), expected)?;
            if parent_sync_pending {
                sync_mailbox_parent(&codex_thread_store::thread_mailbox_path(&home, id))?;
            }
            Ok::<(), io::Error>(())
        })
        .await
        .map_err(io::Error::other)??;
        self.parent_sync_pending = false;
        Ok(())
    }

    pub(super) async fn save(
        &mut self,
        mut next: MailboxSnapshot,
    ) -> io::Result<MailboxSaveOutcome> {
        // A freshly created receiver may still have a lazy rollout. Do not
        // acknowledge mail for a receiver whose identity cannot be reopened.
        let owner = self.owner.upgrade();
        if let Some(rollout) = &self.unmaterialized_rollout {
            if owner.is_some() {
                rollout.persist().await.map_err(io::Error::other)?;
                rollout.flush_durable().await.map_err(io::Error::other)?;
            } else if codex_rollout::find_thread_rollout_paths(&self.home, self.id)
                .await?
                .is_empty()
            {
                return Err(io::Error::other(
                    "mailbox receiver closed before its rollout was materialized",
                ));
            }
            self.unmaterialized_rollout = None;
        }
        let expected = self.snapshot.generation;
        next.generation = Uuid::now_v7();
        let home = self.home.clone();
        let id = self.id;
        let (next, parent_sync) = tokio::task::spawn_blocking(move || {
            let _lease = confirm_current(&home, id, owner.as_ref(), expected)?;
            let path = codex_thread_store::thread_mailbox_path(&home, id);
            let bytes = serde_json::to_vec(&next)?;
            if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_SNAPSHOT_BYTES {
                tracing::warn!(receiver = %id, snapshot_bytes = bytes.len(),
                    pending_count = next.pending.len(), stale_tombstones = next.stale_followups.len(),
                    "durable mailbox snapshot size limit reached");
                return Err(io::Error::other("durable mailbox storage is full"));
            }
            // This write API can only fail before rename. Retain the installed
            // generation even if the separate parent durability barrier fails.
            codex_file_system::write_bytes_atomically_with_file_sync(&path, &bytes)?;
            let parent_sync = sync_mailbox_parent(&path);
            Ok((next, parent_sync))
        }).await.map_err(io::Error::other)??;
        self.snapshot = next;
        self.reclamation_debt.clear();
        self.parent_sync_pending = parent_sync.is_err();
        Ok(match parent_sync {
            Ok(()) => MailboxSaveOutcome::Durable,
            Err(error) => MailboxSaveOutcome::InstalledWithoutParentSync(error),
        })
    }
}

#[cfg(not(windows))]
fn sync_mailbox_parent(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::other(MAILBOX_PATH_HAS_NO_PARENT))?;
    std::fs::File::open(parent)?.sync_all()
}

// Match the Windows atomic writer's best-effort directory sync policy. A
// mailbox retry only repeats this barrier; it must not replace the envelope.
#[cfg(windows)]
fn sync_mailbox_parent(path: &Path) -> io::Result<()> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let parent = path.parent().ok_or_else(|| io::Error::other(MAILBOX_PATH_HAS_NO_PARENT))?;
    let result = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(parent)
        .and_then(|directory| directory.sync_all());
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied
                    | io::ErrorKind::Unsupported
                    | io::ErrorKind::InvalidInput
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "{} was replaced, but synchronizing its parent directory failed: {error}",
                path.display()
            ),
        )),
    }
}

fn confirm_current(
    home: &Path,
    id: ThreadId,
    owner: Option<&Arc<SessionStorageOwnership>>,
    expected: Uuid,
) -> io::Result<Option<codex_file_system::AtomicWriteLock>> {
    let parked_lease = if owner.is_none() {
        // Queue-only delivery can use a retained queue while parked.
        // Share the live session's owner (and hard deletion's lock).
        let path = home.join("tool-history").join(format!("{id}.owner"));
        Some(codex_file_system::try_acquire_atomic_write_lock(&path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "mailbox receiver is attached to another session; retry",
            )
        })?)
    } else {
        None
    };
    if home.join("tool-history").join(format!("{id}.retired")).try_exists()? {
        return Err(io::Error::other("mailbox receiver storage was permanently retired"));
    }
    if parked_lease.is_some()
        && read_snapshot(&codex_thread_store::thread_mailbox_path(home, id))?.generation != expected
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "retained mailbox is stale; reattach the receiver before retrying",
        ));
    }
    Ok(parked_lease)
}

fn read_snapshot(path: &Path) -> io::Result<MailboxSnapshot> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(MailboxSnapshot::default());
        }
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_SNAPSHOT_BYTES {
        return Err(io::Error::other("durable mailbox snapshot exceeds its size limit"));
    }
    let snapshot: MailboxSnapshot = serde_json::from_slice(&bytes)?;
    if snapshot.generation.is_nil() || snapshot.pending.iter().any(|mail| mail.id.is_none()) {
        return Err(io::Error::other("invalid durable mailbox snapshot identity"));
    }
    let trigger_ids: HashSet<_> = snapshot.pending.iter()
        .filter(|mail| mail.trigger_turn)
        .filter_map(|mail| mail.id.as_ref())
        .collect();
    // Tool-triggered mail must carry the same exact attempt across reattach.
    // Host notifications and initial spawn mail do not use this tool ID namespace.
    if snapshot.typed_followups.keys().any(|id| !trigger_ids.contains(id))
        || trigger_ids.iter().any(|id| id.as_str().starts_with(TOOL_MESSAGE_ID_PREFIX)
            && !snapshot.typed_followups.contains_key(*id))
        || snapshot.pending.iter().any(|mail| mail.id.as_ref().is_some_and(|id|
            snapshot.stale_followups.contains(id)))
    {
        return Err(io::Error::other("invalid durable follow-up disposition"));
    }
    Ok(snapshot)
}

use std::io::Error as IoError;
use std::sync::Arc;

use codex_protocol::protocol::RolloutItem;
use time::OffsetDateTime;

use super::CapturedRolloutArtifact;
use super::CapturedRolloutItem;
use super::CapturedRolloutPayload;
use super::DiagnosticOriginSource;
use super::MAX_PENDING_ROLLOUT_BYTES;
use super::RolloutCmd;
use super::RolloutLineRef;
use super::RolloutRecorder;

/// Some records were handed to the writer before an ordered batch failed.
/// This is a queue-ownership boundary, not a durability acknowledgement.
#[derive(Debug, thiserror::Error)]
#[error("rollout batch failed after accepting {accepted} of {total} records; do not replay the accepted prefix: {source}")]
pub struct RolloutBatchAdmissionError {
    pub accepted: usize,
    pub total: usize,
    #[source]
    source: IoError,
}

fn rollout_admission_bytes(items: &[RolloutItem]) -> std::io::Result<u32> {
    serialized_admission_bytes(items, items.len())
}

// Zero selects direct artifact spooling instead of retaining a full item.
fn ordered_item_admission_bytes(item: &RolloutItem) -> std::io::Result<u32> {
    match rollout_admission_bytes(std::slice::from_ref(item)) {
        Ok(charge) => Ok(charge),
        Err(_) if crate::payload_artifact::is_spooled_before_admission(item) => {
            crate::payload_artifact::validate_replay_size(item)?;
            Ok(0)
        }
        Err(error) => Err(error),
    }
}

fn serialized_admission_bytes(
    items: &(impl serde::Serialize + ?Sized),
    count: usize,
) -> std::io::Result<u32> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len().saturating_mul(4));
            if self.0 > MAX_PENDING_ROLLOUT_BYTES {
                return Err(IoError::other(
                    "rollout batch exceeds pending byte budget; no items accepted",
                ));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // Account for decoded structure as well as payload bytes. Count before
    // cloning, without allocating a second serialized copy of the batch.
    let mut counter =
        Counter(count.saturating_mul(
            std::mem::size_of::<CapturedRolloutItem>() + std::mem::size_of::<RolloutItem>() + 256,
        ));
    serde_json::to_writer(&mut counter, items).map_err(IoError::other)?;
    Ok(counter.0 as u32)
}

struct OrderedAdmission {
    charges: Vec<u32>,
    batch_bytes: usize,
    needs_spool: bool,
}

impl OrderedAdmission {
    fn new(count: usize) -> Self {
        Self {
            charges: Vec::new(),
            batch_bytes: if count == 0 { 8 } else { 4 },
            needs_spool: false,
        }
    }

    fn add(&mut self, count: usize, charge: u32) {
        self.needs_spool |= charge == 0;
        if count > 1 || charge == 0 {
            self.charges.push(charge);
        }
        // A singleton contains two brackets; a batch has two total and one
        // comma between items. The encoded-byte charge is multiplied by four.
        self.batch_bytes = self.batch_bytes.saturating_add((charge as usize).saturating_sub(4));
    }

    fn measure(items: &[RolloutItem]) -> std::io::Result<Self> {
        let mut result = Self::new(items.len());
        for item in items {
            result.add(items.len(), ordered_item_admission_bytes(item)?);
        }
        Ok(result)
    }
}

impl RolloutRecorder {
    /// Preflight a complete response batch before image decode, cloning, or
    /// acceptance. Borrow payloads while using the writer's exact wire shape
    /// and pending-memory charge; this does not reserve queue capacity.
    pub fn validate_response_items(
        items: &[codex_protocol::models::ResponseItem],
    ) -> std::io::Result<()> {
        #[derive(serde::Serialize)]
        #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
        enum BorrowedItem<'a> {
            ResponseItem(&'a codex_protocol::models::ResponseItem),
        }
        let borrowed = items
            .iter()
            .map(BorrowedItem::ResponseItem)
            .collect::<Vec<_>>();
        serialized_admission_bytes(&borrowed, items.len()).map(|_| ()).map_err(|error| {
            IoError::new(std::io::ErrorKind::InvalidInput, format!(
                "Input batch exceeds the 64 MiB rollout admission budget (four times serialized bytes plus record overhead); no items accepted. Use fewer or smaller images/text. {error}"
            ))
        })
    }

    /// Submit one owned batch without splitting or spilling it. A batch
    /// over the byte limit is rejected before any record is admitted.
    pub async fn record_canonical_items(&self, items: Vec<RolloutItem>) -> std::io::Result<()> {
        // Keep reservation order across sizing: a later submission may not
        // pass this one just because its batch is cheaper to serialize.
        let enqueue_guard = self.acquire_record_enqueue_guard().await?;
        if items.is_empty() {
            return Ok(());
        }
        let (items, admission_bytes, enqueue_guard) = tokio::task::spawn_blocking(move || {
            let admission_bytes = rollout_admission_bytes(&items)?;
            Ok::<_, IoError>((items, admission_bytes, enqueue_guard))
        })
        .await
        .map_err(IoError::other)??;
        self.enqueue_sized_items(
            items.into_iter(),
            admission_bytes,
            &DiagnosticOriginSource::Unknown,
            0,
            enqueue_guard,
        )
        .await
    }

    /// Queue canonical items in writer order and return once the bounded queue owns them.
    /// A materialized rollout is appended to promptly afterwards, off the caller's path, so a
    /// turn that never reaches its terminal barrier still leaves its items on disk. A later
    /// persist/flush/shutdown command remains the write-completion barrier for the queued
    /// prefix; an unmaterialized rollout keeps waiting for that barrier.
    pub async fn record_canonical_items_ordered(
        &self,
        items: Vec<RolloutItem>,
    ) -> std::io::Result<()> {
        self.record_canonical_items_ordered_with_origins(items, &DiagnosticOriginSource::Unknown)
            .await
    }

    /// A bulk failure can carry a `RolloutBatchAdmissionError` as the inner
    /// I/O error. Do not resubmit records already handed to the writer.
    pub async fn record_canonical_items_ordered_with_origins(
        &self,
        items: Vec<RolloutItem>,
        origins: &DiagnosticOriginSource,
    ) -> std::io::Result<()> {
        self.record_owned_canonical_items_ordered(items, origins)
            .await
            .map(drop)
    }

    /// Admit a batch whose producer already owns the items. Return that same
    /// allocation for the caller's ordered projection after successful handoff.
    pub async fn record_owned_canonical_items_ordered(
        &self,
        items: Vec<RolloutItem>,
        origins: &DiagnosticOriginSource,
    ) -> std::io::Result<Vec<RolloutItem>> {
        let count = items.len();
        let (items, admission) = tokio::task::spawn_blocking(move || {
            let admission = OrderedAdmission::measure(&items)?;
            Ok::<_, IoError>((Arc::new(items), admission))
        })
        .await
        .map_err(IoError::other)??;
        let mut accepted = 0;
        self.submit_measured_ordered_batch(&items, origins, admission, &mut accepted)
            .await
            .map_err(|source| {
                if accepted == 0 {
                    source
                } else {
                    IoError::new(source.kind(), RolloutBatchAdmissionError {
                        accepted,
                        total: count,
                        source,
                    })
                }
            })?;
        Ok(Arc::unwrap_or_clone(items))
    }

    async fn submit_measured_ordered_batch(
        &self,
        items: &Arc<Vec<RolloutItem>>,
        origins: &DiagnosticOriginSource,
        OrderedAdmission { charges, batch_bytes, needs_spool }: OrderedAdmission,
        accepted: &mut usize,
    ) -> std::io::Result<()> {
        if !needs_spool && batch_bytes <= MAX_PENDING_ROLLOUT_BYTES {
            return self
                .record_canonical_items_with_admission(items, batch_bytes as u32, origins, 0)
                .await;
        }

        let mut start = 0;
        let mut charge = 0usize;
        for (index, next) in charges.into_iter().enumerate() {
            if next == 0 {
                if index > start {
                    self.record_canonical_items_with_admission(
                        &items[start..index],
                        charge as u32,
                        origins,
                        start,
                    )
                    .await?;
                    *accepted = index;
                }
                // Release preceding lazy/failed-write admission before staging.
                self.persist().await?;
                self.record_replay_artifact(Arc::clone(items), index).await?;
                *accepted = index + 1;
                self.persist().await?;
                start = index + 1;
                charge = 0;
                continue;
            }
            let next = next as usize;
            if index > start && charge.saturating_add(next) > MAX_PENDING_ROLLOUT_BYTES / 2 {
                self.record_canonical_items_with_admission(
                    &items[start..index],
                    charge as u32,
                    origins,
                    start,
                )
                .await?;
                *accepted = index;
                // Lazy pending items release admission only after materialization.
                // No enqueue gate is held across this barrier.
                self.persist().await?;
                start = index;
                charge = 0;
            }
            charge = charge.saturating_add(next);
        }
        if start < items.len() {
            self.record_canonical_items_with_admission(&items[start..], charge as u32, origins, start)
                .await?;
            *accepted = items.len();
        }
        self.persist().await
    }

    async fn record_replay_artifact(
        &self,
        items: Arc<Vec<RolloutItem>>,
        index: usize,
    ) -> std::io::Result<()> {
        let enqueue_guard = Arc::clone(&self.writer_task.enqueue_gate)
            .acquire_owned()
            .await
            .map_err(|_| IoError::other("rollout enqueue gate is closed"))?;
        self.writer_task.ensure_active("record context replay")?;
        // Only the small reference is retained in pending memory. The enqueue
        // gate bounds staging to one streaming publisher per writer, including
        // cancellation while its blocking filesystem operation is still live.
        let reference_charge = (crate::payload_artifact::INLINE_BYTES * 4
            + std::mem::size_of::<CapturedRolloutItem>()
            + 256) as u32;
        let admission = Arc::new(
            Arc::clone(&self.writer_task.pending_bytes)
                .try_acquire_many_owned(reference_charge)
                .map_err(|_| {
                    IoError::other("rollout pending byte budget exhausted; no items accepted")
                })?,
        );
        let path = self.rollout_path.clone();
        let captured_at = OffsetDateTime::now_utc();
        let tx = self.tx.clone();
        let (captured, enqueue_guard, tx) = tokio::task::spawn_blocking(move || {
            let retention = crate::payload_artifact::lock_publication(&path)?;
            let sync_owner = crate::payload_artifact::PayloadSyncOwner::new(&path);
            let item = &items[index];
            let line = RolloutLineRef::new(item, captured_at)?;
            let reference = crate::payload_artifact::store_replay(
                &path,
                item,
                line.timestamp,
                line.format_version,
            )?;
            Ok::<_, IoError>((
                CapturedRolloutItem {
                    captured_at,
                    item: CapturedRolloutPayload::Artifact(Arc::new(CapturedRolloutArtifact {
                        line: reference,
                        _retention: retention,
                        _sync_owner: sync_owner,
                    })),
                    diagnostic_origin: None,
                    admission: Some(admission),
                },
                enqueue_guard,
                tx,
            ))
        })
        .await
        .map_err(IoError::other)??;
        let result = tx
            .send(RolloutCmd::AddItems { items: vec![captured] })
            .await
            .map_err(|error| {
                self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed to queue context replay: {error}"))
                })
            });
        drop(enqueue_guard);
        result
    }

    async fn acquire_record_enqueue_guard(
        &self,
    ) -> std::io::Result<tokio::sync::OwnedSemaphorePermit> {
        let enqueue_guard = Arc::clone(&self.writer_task.enqueue_gate)
            .acquire_owned()
            .await
            .map_err(|_| IoError::other("rollout enqueue gate is closed"))?;
        self.writer_task.ensure_active("record rollout items")?;
        Ok(enqueue_guard)
    }

    async fn record_canonical_items_with_admission(
        &self,
        items: &[RolloutItem],
        admission_bytes: u32,
        origins: &DiagnosticOriginSource,
        offset: usize,
    ) -> std::io::Result<()> {
        let mut enqueue_guard = self.acquire_record_enqueue_guard().await?;
        if matches!(origins, DiagnosticOriginSource::Captured(_))
            && self.writer_task.pending_bytes.available_permits() < admission_bytes as usize
        {
            // No part of this observation has been admitted. Drain the existing
            // prefix through the same owner and retry admission once; do not
            // duplicate an observation after an uncertain write.
            drop(enqueue_guard);
            self.persist().await?;
            enqueue_guard = self.acquire_record_enqueue_guard().await?;
        }
        self.enqueue_sized_items(items.iter().cloned(), admission_bytes, origins, offset, enqueue_guard)
            .await
    }

    async fn enqueue_sized_items(
        &self,
        items: impl ExactSizeIterator<Item = RolloutItem> + Send,
        admission_bytes: u32,
        origins: &DiagnosticOriginSource,
        offset: usize,
        enqueue_guard: tokio::sync::OwnedSemaphorePermit,
    ) -> std::io::Result<()> {
        if items.len() == 0 {
            return Ok(());
        }
        // Callers measured these exact items before admission. The iterator
        // materializes records only after the byte permit has been acquired.
        let admission = Arc::new(Arc::clone(&self.writer_task.pending_bytes)
            .try_acquire_many_owned(admission_bytes)
            .map_err(|_| IoError::other("rollout pending byte budget exhausted; no items accepted; use an explicit persistence barrier to retry retained records"))?);
        let result = self
            .tx
            .send(RolloutCmd::AddItems {
                // Capture once, here: this is when the caller produced these
                // records, and it is the only point that still knows.
                items: {
                    let captured_at = match origins {
                        DiagnosticOriginSource::Captured(origin) => {
                            let nanos = i128::from(origin.timestamp.timestamp()) * 1_000_000_000
                                + i128::from(origin.timestamp.timestamp_subsec_nanos());
                            OffsetDateTime::from_unix_timestamp_nanos(nanos)
                                .unwrap_or_else(|_| OffsetDateTime::now_utc())
                        }
                        _ => OffsetDateTime::now_utc(),
                    };
                    let origin_timestamp = chrono::DateTime::from_timestamp_millis(
                        captured_at.unix_timestamp() * 1_000 + i64::from(captured_at.millisecond()),
                    );
                    items
                        .enumerate()
                        .map(|(index, item)| {
                            let diagnostic_origin = origin_timestamp
                                .and_then(|timestamp| origins.origin_for(offset + index, &item, timestamp))
                                .map(Box::new);
                            let mut captured = CapturedRolloutItem::new(item, captured_at);
                            captured.diagnostic_origin = diagnostic_origin;
                            captured.admission = Some(Arc::clone(&admission));
                            captured
                        })
                        .collect()
                },
            })
            .await
            .map_err(|e| {
                self.writer_task.terminal_failure().unwrap_or_else(|| {
                    IoError::other(format!("failed to queue rollout items: {e}"))
                })
            });
        drop(enqueue_guard);
        result?;
        Ok(())
    }
}

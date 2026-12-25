//! Owns folding rollout items into one thread metadata row.

use std::path::Path;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionSource;
use codex_state::ExtractionOutcome;
use codex_state::ThreadMetadataBuilder;
use codex_state::ThreadMetadataRolloutReducer;

use crate::compression;
use crate::metadata::row_builder::builder_from_items;
use crate::metadata::row_builder::builder_from_session_meta;

#[derive(Default)]
pub(crate) struct RolloutMetadataAccumulator {
    metadata: Option<codex_state::ThreadMetadata>,
    reducer: Option<ThreadMetadataRolloutReducer>,
    has_metadata_builder: bool,
    parent_thread_id: Option<ThreadId>,
    saw_item: bool,
    pub(super) saw_first_session_meta: bool,
    has_canonical_session_meta: bool,
    persisted_recency_at: bool,
}

impl RolloutMetadataAccumulator {
    /// A record classified as irrelevant still proves the rollout is not empty.
    pub(super) fn note_undecoded_record(&mut self, rollout_path: &Path) {
        self.begin_projection(rollout_path);
    }

    fn begin_projection(&mut self, rollout_path: &Path) {
        self.saw_item = true;
        if self.metadata.is_none() {
            let builder = builder_from_items(&[], rollout_path);
            self.has_metadata_builder = builder.is_some();
            // A late SessionMeta may supply the identity for a nonstandard filename.
            // Until then, fold events into a provisional projection instead of
            // retaining arbitrarily many user messages and settings snapshots.
            let builder = builder.unwrap_or_else(|| {
                ThreadMetadataBuilder::new(
                    ThreadId::new(),
                    rollout_path.to_path_buf(),
                    DateTime::<Utc>::UNIX_EPOCH,
                    SessionSource::default(),
                )
            });
            self.metadata = Some(builder.build());
            self.reducer = Some(ThreadMetadataRolloutReducer::default());
        }
    }

    pub(crate) fn push(&mut self, item: RolloutItem, rollout_path: &Path) {
        self.begin_projection(rollout_path);
        if let RolloutItem::SessionMeta(meta_line) = &item
            && !self.saw_first_session_meta
        {
            self.saw_first_session_meta = true;
            if let Some(builder) = builder_from_session_meta(meta_line, rollout_path) {
                self.parent_thread_id = builder.parent_thread_id;
                let mut canonical = builder.build();
                if let Some(projected) = self.metadata.take() {
                    // Before the first SessionMeta, only these non-setting
                    // fields can change. The reducer retains settings in order.
                    canonical.title = projected.title;
                    canonical.preview = projected.preview;
                    canonical.first_user_message = projected.first_user_message;
                    canonical.tokens_used = projected.tokens_used;
                    if self.persisted_recency_at {
                        canonical.recency_at = projected.recency_at;
                    }
                }
                self.metadata = Some(canonical);
                self.has_metadata_builder = true;
                self.has_canonical_session_meta = true;
            }
        }
        if codex_state::latest_rollout_recency_at(std::slice::from_ref(&item)).is_some() {
            self.persisted_recency_at = true;
        }
        if let (Some(projected), Some(streaming_reducer)) =
            (self.metadata.as_mut(), self.reducer.as_mut())
        {
            streaming_reducer.apply_item(projected, &item);
        }
    }

    pub(crate) async fn finish(
        self,
        rollout_path: &Path,
        parse_errors: usize,
    ) -> anyhow::Result<ExtractionOutcome> {
        if !self.saw_item {
            return Err(anyhow::anyhow!(
                "{}: {}",
                crate::recorder::EMPTY_SESSION_FILE,
                rollout_path.display()
            ));
        }

        let mut metadata = self
            .metadata
            .filter(|_| self.has_metadata_builder)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "rollout missing metadata builder: {}",
                    rollout_path.display()
                )
            })?;
        let reducer = self.reducer.ok_or_else(|| {
            anyhow::anyhow!(
                "rollout metadata projection is missing its reducer: {}",
                rollout_path.display()
            )
        })?;
        reducer.finish(&mut metadata);
        if let Some(updated_at) = file_modified_time_utc(rollout_path).await {
            metadata.updated_at = updated_at;
            if !self.persisted_recency_at {
                metadata.recency_at = updated_at;
            }
        }
        Ok(ExtractionOutcome {
            metadata,
            parent_thread_id: self.parent_thread_id,
            has_canonical_session_meta: self.has_canonical_session_meta,
            parse_errors,
            unresolved_payloads: 0,
        })
    }
}

async fn file_modified_time_utc(path: &Path) -> Option<DateTime<Utc>> {
    let modified = compression::file_modified_time(path).await.ok()??;
    DateTime::<Utc>::from_timestamp(modified.unix_timestamp(), modified.nanosecond())
}

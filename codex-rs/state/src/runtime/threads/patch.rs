//! Applies a metadata patch to a row in one transaction.

use super::ExplicitThreadGitFields;
use super::metadata_preview;
use super::spawn::thread_spawn_parent_thread_id_from_source_str;
use crate::runtime::StateRuntime;
use crate::runtime::projects::project_not_found;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use sqlx::Connection as _;
use crate::runtime::threads::git_compatibility_outbox::ThreadGitCompatibilityRecord;

/// SQLite committed. Inferred lineage runs afterward and may fail independently.
#[derive(Debug)]
pub struct ThreadMetadataPatchCommit {
    pub metadata: crate::ThreadMetadata,
    /// Last required publication, whether this patch enqueued it or found it pending.
    pub git_compatibility_sequence: Option<i64>,
    pub lineage_result: anyhow::Result<()>,
}

type GitCompatibilityRecordBuilder = fn(
    &crate::ThreadMetadata,
    &crate::ThreadMetadata,
) -> anyhow::Result<ThreadGitCompatibilityRecord>;

impl StateRuntime {
    /// Advance requested recency in the metadata writer's existing transaction,
    /// returning the same authoritative projection instead of rereading later.
    pub async fn patch_thread_metadata_with_recency(
        &self,
        fallback: &crate::ThreadMetadata,
        advance_recency_at: Option<DateTime<Utc>>,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
    ) -> anyhow::Result<crate::ThreadMetadata> {
        let commit = self
            .patch_thread_metadata_transaction(
                fallback.id,
                Some(fallback),
                advance_recency_at,
                patch,
                None::<(ExplicitThreadGitFields, GitCompatibilityRecordBuilder)>,
            )
            .await?;
        commit.lineage_result?;
        Ok(commit.metadata)
    }

    /// Atomically commit a patch to an existing thread and enqueue its changed
    /// explicit Git tuple when the caller requires rollout compatibility.
    /// The callback runs synchronously against the exact before/after rows under
    /// the SQLite writer reservation; it must not perform I/O. Its error rolls
    /// back both writes. An unchanged explicit value or established clear does
    /// not call it unless another explicit field changed.
    ///
    /// A successful outer result means the SQLite transaction committed. Check
    /// `lineage_result` separately, even if there was no new intent.
    pub async fn patch_thread_metadata_with_git_compatibility(
        &self,
        id: ThreadId,
        advance_recency_at: Option<DateTime<Utc>>,
        explicit_git_fields: ExplicitThreadGitFields,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
        build_record: impl FnOnce(
            &crate::ThreadMetadata,
            &crate::ThreadMetadata,
        ) -> anyhow::Result<ThreadGitCompatibilityRecord>
        + Send,
    ) -> anyhow::Result<ThreadMetadataPatchCommit> {
        self.patch_thread_metadata_transaction(
            id,
            None,
            advance_recency_at,
            patch,
            Some((explicit_git_fields, build_record)),
        )
        .await
    }

    async fn patch_thread_metadata_transaction(
        &self,
        id: ThreadId,
        fallback: Option<&crate::ThreadMetadata>,
        advance_recency_at: Option<DateTime<Utc>>,
        patch: impl FnOnce(&mut crate::ThreadMetadata) -> Result<(), String> + Send,
        git: Option<(
            ExplicitThreadGitFields,
            impl FnOnce(
                &crate::ThreadMetadata,
                &crate::ThreadMetadata,
            ) -> anyhow::Result<ThreadGitCompatibilityRecord>
            + Send,
        )>,
    ) -> anyhow::Result<ThreadMetadataPatchCommit> {
        let mut durable_connection = if git.is_some() {
            Some(self.acquire_extra_durability_connection().await?)
        } else {
            None
        };
        let mut tx = if let Some(connection) = durable_connection.as_mut() {
            connection.connection.begin_with("BEGIN IMMEDIATE").await?
        } else {
            self.pool.begin_with("BEGIN IMMEDIATE").await?
        };
        let current = Self::get_thread_with_clear_mask_on_connection(&mut tx, id).await?;
        let before = current.as_ref().map(|(metadata, _)| metadata);
        let mut metadata = before
            .or(fallback)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("thread metadata unavailable before git update: {id}"))?;
        patch(&mut metadata).map_err(anyhow::Error::msg)?;
        let fields = git.as_ref().map(|(fields, _)| *fields).unwrap_or_default();
        let is_git_patch = git.is_some();
        if is_git_patch {
            anyhow::ensure!(metadata.id == id, "Git patch changed the thread ID");
        }
        let updates_current = before.is_some_and(|before| metadata.id == before.id);
        let mut explicit_git_changed = false;
        let mut row_changed = true;
        if let Some((before, previous_clear_mask)) = current.as_ref()
            && metadata.id == before.id
        {
            let new_clear_mask = (previous_clear_mask & !fields.mask()) | fields.clear_mask(&metadata);
            explicit_git_changed = (fields.sha && metadata.git_sha != before.git_sha)
                || (fields.branch && metadata.git_branch != before.git_branch)
                || (fields.origin_url && metadata.git_origin_url != before.git_origin_url)
                || new_clear_mask != *previous_clear_mask;

            // Compare the effective patch, not values that existing ownership
            // rules would discard. A named recency touch still makes a write.
            metadata.session_id = before.session_id.or(metadata.session_id);
            metadata.current_parent_thread_id = before.current_parent_thread_id;
            metadata.recency_at = before.recency_at;
            if new_clear_mask & 1 != 0 {
                metadata.git_sha = None;
            }
            if new_clear_mask & 2 != 0 {
                metadata.git_branch = None;
            }
            if new_clear_mask & 4 != 0 {
                metadata.git_origin_url = None;
            }
            if metadata != *before {
                let preview = metadata_preview(&metadata);
                metadata.preview = if preview.is_empty() {
                    before.preview.clone()
                } else {
                    Some(preview.to_owned())
                };
                metadata.first_user_message = metadata
                    .first_user_message
                    .take()
                    .filter(|message| !message.is_empty())
                    .or_else(|| before.first_user_message.clone());
            }
            row_changed = metadata != *before || new_clear_mask != *previous_clear_mask;
        }
        if let Some(id) = metadata.project_id.as_deref() {
            let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
            anyhow::ensure!(exists != 0, "{}", project_not_found(&id));
        }
        if row_changed || advance_recency_at.is_some() {
            // Reuse the locked lookup unless this generic patch retargeted a
            // different ID; the original row says nothing about that target.
            let insert = if metadata.id == id {
                before.is_none()
            } else {
                !Self::thread_exists_on_writer(&mut tx, metadata.id).await?
            };
            self.write_thread_on_connection(
                &mut tx,
                &metadata,
                /*allocate_timestamps*/ true,
                /*allocate_insert_recency*/ insert,
                Some((fields, advance_recency_at.filter(|_| updates_current))),
            )
            .await?;
            // A missing fallback row must seed legacy insert timestamps before an
            // explicit recency touch, including the epoch-zero insert trigger.
            if !updates_current && let Some(recency) = advance_recency_at {
                let recency = self.allocate_thread_recency_at(recency)?;
                Self::touch_thread_recency_at_on_connection(&mut tx, metadata.id, recency).await?;
            }
            metadata = Self::get_thread_on_connection(&mut tx, metadata.id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("thread metadata disappeared during patch"))?;
        }
        let git_compatibility_sequence = if let (Some(before), Some((_, build_record))) = (before, git)
            && explicit_git_changed
        {
            let record = build_record(before, &metadata)?;
            Some(Self::enqueue_thread_git_compatibility_intent(&mut tx, &metadata, record).await?.sequence)
        } else if is_git_patch {
            // An unchanged resend must settle the earlier committed update instead
            // of claiming compatibility success merely because it added no intent.
            sqlx::query_scalar(
                "SELECT sequence FROM thread_git_compatibility_outbox WHERE thread_id = ? ORDER BY sequence DESC LIMIT 1",
            )
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        tx.commit().await?;
        // The pool may only have one slot. Return the connection before lineage.
        if let Some(connection) = durable_connection {
            connection.restore().await;
        }
        // Check the durable parent when inference can change the response. The
        // source parent may lose to an existing edge or a deleted endpoint.
        let lineage_result = async {
            let Some(parent) = thread_spawn_parent_thread_id_from_source_str(&metadata.source) else {
                return Ok(());
            };
            if self.resolve_inferred_thread_spawn_edge(parent, metadata.id).await?
                && metadata.current_parent_thread_id.is_none()
            {
                let parent = sqlx::query_scalar::<_, String>(
                    "SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = ?",
                )
                .bind(metadata.id.to_string())
                .fetch_optional(self.pool.as_ref())
                .await?;
                metadata.current_parent_thread_id = parent.map(ThreadId::try_from).transpose()?;
            }
            Ok(())
        }
        .await;
        Ok(ThreadMetadataPatchCommit {
            metadata,
            git_compatibility_sequence,
            lineage_result,
        })
    }

    /// Read repair owns only its named fields. Do not recreate a concurrently
    /// deleted row or allocate artificial recency for an otherwise read-only operation.
    pub async fn patch_existing_thread_metadata(
        &self,
        id: ThreadId,
        patch: impl FnOnce(&mut crate::ThreadMetadata) + Send,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(mut current) = Self::get_thread_on_connection(&mut tx, id).await? else {
            return Ok(false);
        };
        let previous = current.clone();
        patch(&mut current);
        if current != previous {
            self.upsert_thread_on_connection(&mut tx, &current, false)
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

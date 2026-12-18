use super::file_modified_time_utc;
use super::spawn::thread_spawn_parent_thread_id_from_source_str;
use crate::ThreadMetadataBuilder;
use crate::runtime::StateRuntime;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;

impl StateRuntime {
    /// The source owner supplies a bounded, nonblocking fence. It is taken
    /// only after SQLite admits the write, and the returned guard stays held
    /// until the committed observation settles.
    pub async fn reconcile_thread_metadata<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
    ) -> anyhow::Result<()> {
        self.reconcile_thread_metadata_inner(extracted, expected, source_fence, None, None)
            .await
    }

    /// Replace the fallback compatibility names observed for a discovery batch.
    /// Existing explicit titles and clears are never altered here.
    pub async fn update_backfill_legacy_names(
        &self,
        claim: &crate::BackfillClaim,
        names: &std::collections::HashMap<ThreadId, Option<String>>,
    ) -> anyhow::Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        Self::ensure_backfill_claim_on_writer(&mut tx, claim).await?;
        sqlx::query(
            "UPDATE threads SET legacy_name = names.value FROM json_each(?) AS names
             WHERE threads.id = names.key AND threads.legacy_name IS NOT names.value
               AND NOT threads.title_is_explicit",
        )
        .bind(serde_json::to_string(names)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Publish a backfill candidate only under its current lease. Keep the row
    /// and edge commits separate so retryable inference failures don't discard
    /// indexed metadata. A handoff between commits prevents the old worker from
    /// writing the edge; the successor resumes from the durable checkpoint.
    pub async fn reconcile_backfill_thread_metadata<G: Send + 'static>(
        &self,
        claim: &crate::BackfillClaim,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        parent_thread_id: Option<ThreadId>,
    ) -> anyhow::Result<()> {
        self.reconcile_thread_metadata_inner(
            extracted, expected, source_fence, Some(claim), parent_thread_id,
        )
        .await
    }

    async fn reconcile_thread_metadata_inner<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        claim: Option<&crate::BackfillClaim>,
        parent_thread_id: Option<ThreadId>,
    ) -> anyhow::Result<()> {
        let runtime = self.clone();
        let extracted = extracted.clone();
        let expected = expected.cloned();
        let claim = claim.cloned();
        // Dropping the request must not release file custody while SQLx can
        // still settle an already-dispatched commit on its worker.
        tokio::spawn(async move {
            runtime.reconcile_thread_metadata_on_writer(
                &extracted, expected.as_ref(), source_fence, claim.as_ref(),
            )
            .await?;
            if let (Some(claim), Some(parent_thread_id)) = (claim.as_ref(), parent_thread_id)
                && !Self::thread_spawn_edge_exists(runtime.pool.as_ref(), extracted.id).await?
            {
                let mut tx = runtime.pool.begin_with("BEGIN IMMEDIATE").await?;
                Self::ensure_backfill_claim_on_writer(&mut tx, claim).await?;
                if let Err(err) = Self::insert_thread_spawn_edge_if_absent_on_writer(
                    &mut tx,
                    parent_thread_id,
                    extracted.id,
                )
                .await
                    && !Self::has_deleted_thread_spawn_owner(&mut *tx, parent_thread_id, extracted.id)
                        .await?
                {
                    return Err(err.into());
                }
                tx.commit().await?;
            }
            Ok(())
        })
        .await?
    }

    async fn reconcile_thread_metadata_on_writer<G: Send + 'static>(
        &self,
        extracted: &crate::ThreadMetadata,
        expected: Option<&crate::ThreadMetadata>,
        source_fence: impl FnOnce() -> anyhow::Result<G> + Send + 'static,
        claim: Option<&crate::BackfillClaim>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(claim) = claim {
            Self::ensure_backfill_claim_on_writer(&mut tx, claim).await?;
        }
        let retired = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM deleted_thread_owners WHERE thread_id = ?)",
        )
        .bind(extracted.id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if retired {
            // Rollout remnants do not revoke a committed owner tombstone.
            return Ok(());
        }
        let current = Self::get_thread_on_connection(&mut tx, extracted.id).await?;
        let _source_guard = tokio::task::spawn_blocking(source_fence).await??;
        if expected.is_none()
            && let Some(mut current) = current.clone()
            && current.rollout_path != extracted.rollout_path
        {
            // A completed move can leave the index under its previous path.
            // Repair only location now, then retry extraction from this base.
            current.rollout_path = extracted.rollout_path.clone();
            current.archived_at = extracted.archived_at;
            self.upsert_thread_on_connection(&mut tx, &current, false)
                .await?;
            tx.commit().await?;
            anyhow::bail!("rollout location repaired; retry metadata reconciliation");
        }
        anyhow::ensure!(
            current.as_ref() == expected,
            "thread metadata changed during extraction; stale snapshot rejected"
        );
        let mut merged = extracted.clone();
        if let Some(current) = current {
            if extracted.updated_at < current.updated_at {
                // Identity is immutable and can be recovered independently of newer
                // mutable settings. Do not leave legacy rows permanently unknown.
                if (current.session_id.is_none() && extracted.session_id.is_some())
                    || (current.forked_from_id.is_none() && extracted.forked_from_id.is_some())
                    || (current.rollout_parent_thread_id.is_none()
                        && extracted.rollout_parent_thread_id.is_some())
                {
                    sqlx::query(
                        "UPDATE threads SET session_id = COALESCE(session_id, ?), \
                         forked_from_id = COALESCE(forked_from_id, ?), \
                         rollout_parent_thread_id = COALESCE(rollout_parent_thread_id, ?) WHERE id = ?",
                    )
                    .bind(extracted.session_id.map(|id| id.to_string()))
                    .bind(extracted.forked_from_id.map(|id| id.to_string()))
                    .bind(extracted.rollout_parent_thread_id.map(|id| id.to_string()))
                    .bind(current.id.to_string())
                    .execute(&mut *tx)
                    .await?;
                }
                // Path/archive repair is a separate, narrow operation. The
                // source does not authorize reverting any current row fields.
                tx.commit().await?;
                return Ok(());
            }
            merged.prefer_existing_git_info(&current);
            merged.prefer_existing_explicit_title(&current);
            // A legacy rollout with no model observation cannot clear the last
            // observed model. A known canonical model still takes precedence.
            merged.model = merged.model.or(current.model);
        }
        self.upsert_thread_on_connection(&mut tx, &merged, false)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Apply rollout items incrementally using the underlying database.
    pub async fn apply_rollout_items(
        &self,
        builder: &ThreadMetadataBuilder,
        items: &[RolloutItem],
        updated_at_override: Option<DateTime<Utc>>,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        // Resolve filesystem data before taking the SQLite write reservation.
        let updated_at = match updated_at_override {
            Some(updated_at) => Some(updated_at),
            None => file_modified_time_utc(builder.rollout_path.as_path()).await,
        };
        // Reserve the writer before reading: a deferred transaction could read a
        // stale snapshot and then fail to upgrade after another writer commits.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing_metadata =
            Self::get_thread_on_connection(&mut transaction, builder.id).await?;
        let mut metadata = existing_metadata
            .clone()
            .unwrap_or_else(|| builder.build());
        metadata.session_id = metadata.session_id.or(builder.session_id);
        metadata.forked_from_id = metadata.forked_from_id.or(builder.forked_from_id);
        metadata.rollout_parent_thread_id = metadata.rollout_parent_thread_id.or(builder.parent_thread_id);
        metadata.rollout_path = builder.rollout_path.clone();
        crate::extract::apply_rollout_items(&mut metadata, items);
        if let Some(existing_metadata) = existing_metadata.as_ref() {
            metadata.prefer_existing_git_info(existing_metadata);
        }
        if let Some(updated_at) = updated_at {
            metadata.updated_at = updated_at;
        }
        self.write_thread_on_connection(
            &mut transaction,
            &metadata,
            /*allocate_timestamps*/ true,
            /*allocate_insert_recency*/ existing_metadata.is_none(),
            None,
        )
        .await?;
        transaction.commit().await?;
        let source_parent = thread_spawn_parent_thread_id_from_source_str(&metadata.source);
        if let Some(parent) = source_parent
            && self.resolve_inferred_thread_spawn_edge(parent, metadata.id).await?
        {
            return Ok(());
        }
        // A distinct builder parent can still be usable when the source parent
        // was explicitly deleted. Do not repeat the same rejected inference.
        if let Some(parent) = builder.parent_thread_id
            && Some(parent) != source_parent
        {
            self.infer_thread_spawn_edge_if_absent(parent, builder.id).await?;
        }
        Ok(())
    }
}

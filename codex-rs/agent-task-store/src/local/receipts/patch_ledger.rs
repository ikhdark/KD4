//! Owns durable, exact-attempt patch endpoints and unfinished mutation markers.

use super::super::*;
use crate::MutationEventId;
use std::collections::BTreeSet;

const UNKNOWN_EFFECTS: &str = concat!(
    "The host patch record for this attempt is incomplete. Additional effects or cleanup may be unknown. ",
    "Inspect the workspace before continuing; scoped differences alone do not establish authorship.",
);

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct PatchLedger {
    // The last native write receipt for each endpoint. None means deletion.
    pub(super) postimages: BTreeMap<String, Option<String>>,
    pending: BTreeSet<MutationEventId>,
    unknown: bool,
}

impl PatchLedger {
    async fn load_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        attempt_id: AttemptId,
    ) -> StoreResult<Self> {
        let row = sqlx::query_scalar::<_, Option<String>>(
            "SELECT patch_ledger_json FROM attempts WHERE attempt_id = ?",
        ).bind(attempt_id.to_string()).fetch_optional(&mut **transaction).await?
            .ok_or(StoreError::AttemptNotFound(attempt_id))?;
        match row {
            Some(json) => decode(&json),
            None => Ok(Self { unknown: true, ..Self::default() }),
        }
    }

    pub(super) fn complete(&self) -> bool {
        !self.unknown && self.pending.is_empty()
    }

    async fn source_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        assignment: &Assignment,
        attempt_id: AttemptId,
    ) -> StoreResult<Self> {
        let mut ledger = Self::load_tx(transaction, attempt_id).await?;
        ledger.postimages.retain(|path, _| !crate::scope::is_worker_scratch(assignment, path));
        Ok(ledger)
    }

    pub(super) async fn for_receipt_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        assignment: &Assignment,
        attempt_id: AttemptId,
        risks: &mut Vec<String>,
    ) -> StoreResult<Self> {
        let ledger = Self::source_tx(transaction, assignment, attempt_id).await?;
        if !ledger.complete() && !assignment.write_scope.is_empty() {
            risks.push(UNKNOWN_EFFECTS.into());
        }
        Ok(ledger)
    }
}

impl LocalAgentTaskStore {
    /// The handoff tracker needs known paths even when another patch was
    /// interrupted. The receipt owner independently reads its sealing snapshot.
    pub async fn attempt_patch_paths(
        &self, assignment: &Assignment, attempt_id: AttemptId,
    ) -> StoreResult<(Vec<String>, bool)> {
        let mut transaction = self.pool.begin().await?;
        let ledger = PatchLedger::source_tx(&mut transaction, assignment, attempt_id).await?;
        transaction.commit().await?;
        let complete = ledger.complete();
        Ok((ledger.postimages.into_keys().collect(), complete))
    }

    /// Commit before native mutation. A crash or a racing terminal seal must
    /// see an unresolved operation rather than a falsely complete path list.
    pub async fn begin_attempt_patch(&self, attempt_id: AttemptId) -> StoreResult<MutationEventId> {
        let patch_id = MutationEventId::new();
        self.update_patch_ledger(attempt_id, |ledger| ledger.pending.insert(patch_id)).await?;
        Ok(patch_id)
    }

    pub async fn settle_attempt_patch(
        &self,
        attempt_id: AttemptId,
        patch_id: MutationEventId,
        postimages: BTreeMap<String, Option<String>>,
        exact: bool,
    ) -> StoreResult<()> {
        self.update_patch_ledger(attempt_id, move |ledger| {
            if !ledger.pending.remove(&patch_id) {
                return false;
            }
            ledger.postimages.extend(postimages);
            ledger.unknown |= !exact;
            true
        }).await
    }

    async fn update_patch_ledger(
        &self, attempt_id: AttemptId, update: impl FnOnce(&mut PatchLedger) -> bool + Send,
    ) -> StoreResult<()> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        require_active_current_attempt_tx(&mut transaction, attempt_id).await?;
        let mut ledger = PatchLedger::load_tx(&mut transaction, attempt_id).await?;
        if !update(&mut ledger) {
            return Err(StoreError::CorruptData("patch marker does not match the attempt".into()));
        }
        sqlx::query("UPDATE attempts SET patch_ledger_json = ? WHERE attempt_id = ?")
            .bind(encode(&ledger)?).bind(attempt_id.to_string())
            .execute(&mut *transaction).await?;
        transaction.commit().await?;
        Ok(())
    }
}

//! Owns the immutable receipt row bound to its attempt's seal.

use super::super::*;

/// Recovery shares the immutable insert but has its own eligibility check and rollback.
pub(in crate::local) async fn insert_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    receipt: &mut AgentReceipt,
) -> StoreResult<()> {
    if receipt.status != AgentStatusClaim::Completed {
        let ledger = super::patch_ledger::PatchLedger::for_receipt_tx(
            transaction, assignment, receipt.attempt_id, &mut receipt.risks,
        ).await?;
        super::host_recorded::append_patched(receipt, ledger.postimages.into_keys());
    }
    sqlx::query("INSERT INTO receipts (attempt_id, assignment_id, status, body_json, sealed_at) VALUES (?, ?, ?, ?, ?)")
        .bind(receipt.attempt_id.to_string())
        .bind(receipt.assignment_id.to_string())
        .bind(encode(&receipt.status)?)
        .bind(encode(receipt)?)
        .bind(encode(&receipt.sealed_at)?)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(in crate::local) async fn seal_active_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    receipt: &mut AgentReceipt,
) -> StoreResult<()> {
    insert_receipt_tx(transaction, assignment, receipt).await?;
    let updated = sqlx::query(
        "UPDATE attempts SET state = ?, sealed_at = ? WHERE attempt_id = ? AND state = ?",
    )
    .bind(encode(&receipt.status.attempt_state())?)
    .bind(encode(&receipt.sealed_at)?)
    .bind(receipt.attempt_id.to_string())
    .bind(encode(&AttemptState::Active)?)
    .execute(&mut **transaction)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::AttemptSealed(receipt.attempt_id));
    }
    Ok(())
}

/// Receipt bodies are evidence only when they agree with their relational seal.
pub(in crate::local) async fn load_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<Option<(AgentReceipt, String)>> {
    let row = sqlx::query("SELECT attempt_id, assignment_id, status, body_json, sealed_at FROM receipts WHERE attempt_id = ?")
        .bind(attempt.attempt_id.to_string()).fetch_optional(&mut **transaction).await?;
    let Some(row) = row else {
        if attempt.state.is_terminal() || attempt.sealed_at.is_some() {
            return Err(StoreError::CorruptData("sealed attempt has no receipt".into()));
        }
        return Ok(None);
    };
    let body: String = row.get("body_json");
    let receipt: AgentReceipt = decode(&body)?;
    let status: AgentStatusClaim = decode(&row.get::<String, _>("status"))?;
    let sealed_at: chrono::DateTime<Utc> = decode(&row.get::<String, _>("sealed_at"))?;
    // Failed host review can downgrade lifecycle state without rewriting the
    // worker's immutable completed claim or its relational seal.
    let mut state_matches = status.attempt_state() == attempt.state;
    if !state_matches
        && status == AgentStatusClaim::Completed
        && attempt.state == AttemptState::NeedsMain
    {
        let verdicts = sqlx::query("SELECT assignment_id, kind, status, body_json, updated_at, sealed_at FROM gate_verdicts WHERE attempt_id = ?")
            .bind(attempt.attempt_id.to_string())
            .fetch_all(&mut **transaction)
            .await?;
        for verdict in verdicts {
            let gate: AgentGate = decode(&verdict.get::<String, _>("body_json"))?;
            let gate_sealed_at: chrono::DateTime<Utc> = decode(&verdict.get::<String, _>("sealed_at"))?;
            let gate_updated_at: chrono::DateTime<Utc> =
                decode(&verdict.get::<String, _>("updated_at"))?;
            if verdict.get::<String, _>("assignment_id") != attempt.assignment_id.to_string()
                || gate.assignment_id != attempt.assignment_id
                || verdict.get::<String, _>("kind") != encode(&gate.kind)?
                || verdict.get::<String, _>("status") != encode(&gate.status)?
                || gate.sealed_at != Some(gate_sealed_at)
                || gate.updated_at != gate_updated_at
            {
                return Err(StoreError::CorruptData(
                    "gate verdict does not match its relational seal".into(),
                ));
            }
            state_matches |= gate.status.is_rejected();
        }
    }
    if row.get::<String, _>("attempt_id") != attempt.attempt_id.to_string()
        || row.get::<String, _>("assignment_id") != attempt.assignment_id.to_string()
        || receipt.assignment_id != attempt.assignment_id
        || receipt.attempt_id != attempt.attempt_id
        || receipt.status != status || !state_matches
        || receipt.sealed_at != sealed_at || attempt.sealed_at != Some(sealed_at)
    {
        return Err(StoreError::CorruptData("receipt identity or seal does not match its attempt".into()));
    }
    Ok(Some((receipt, body)))
}

//! Reads the verdicts that earlier versions recorded, and says which attempt they apply to.
use super::*;

async fn load_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Vec<AgentGate>> {
    sqlx::query_scalar::<_, String>("SELECT body_json FROM gates WHERE assignment_id = ? ORDER BY kind")
        .bind(assignment_id.to_string())
        .fetch_all(&mut **transaction)
        .await?
        .into_iter()
        .map(|body| decode(&body))
        .collect()
}

async fn verdict_body_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    kind: GateKind,
) -> StoreResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT body_json FROM gate_verdicts WHERE attempt_id = ? AND kind = ?",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&kind)?)
    .fetch_optional(&mut **transaction)
    .await?)
}

async fn matches_verdict_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    gate: &AgentGate,
) -> StoreResult<bool> {
    let body = verdict_body_tx(transaction, attempt_id, gate.kind).await?;
    Ok(body.as_deref().map(decode::<AgentGate>).transpose()?.as_ref() == Some(gate))
}

/// Only the verdicts on this very attempt. A verdict that is still missing holds nothing up.
pub(super) async fn load_current_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    current_attempt: &Attempt,
) -> Result<Vec<AgentGate>, StoreError> {
    let mut current = Vec::new();
    for gate in load_gates_tx(transaction, assignment_id).await? {
        if gate.status.is_sealed() && matches_verdict_tx(transaction, current_attempt.attempt_id, &gate).await? {
            current.push(gate);
        }
    }
    Ok(current)
}

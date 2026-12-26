//! Owns the attempt rows of an assignment: locking, loading, currency checks, insertion.

use sqlx::Row;

use crate::AssignmentId;
use crate::Attempt;
use crate::AttemptId;
use crate::AttemptState;
use crate::StoreError;
use crate::StoreResult;
use super::assignment_records::ASSIGNMENT_RECORD_VERSION;
use super::assignment_records::RecordAccess;
use super::persisted_values::decode;
use super::persisted_values::encode;
use super::persisted_values::parse_persisted_id;

pub(super) async fn lock_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<()> {
    lock_attempt_for_tx(transaction, attempt_id, RecordAccess::Live).await
}

pub(super) async fn lock_attempt_for_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    access: RecordAccess,
) -> StoreResult<()> {
    let result = sqlx::query(
        "UPDATE attempts SET state = state WHERE attempt_id = ?
         AND EXISTS (SELECT 1 FROM assignments a WHERE a.assignment_id = attempts.assignment_id
                     AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') IN (?, ?) ELSE 0 END)",
    )
        .bind(attempt_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(access.additional_version())
        .execute(&mut **transaction)
        .await?;
    if result.rows_affected() == 0 {
        return Err(StoreError::AttemptNotFound(attempt_id));
    }
    Ok(())
}

pub(super) async fn lock_assignment_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<()> {
    let result = sqlx::query(
        "UPDATE attempts SET state = state WHERE assignment_id = ?
         AND EXISTS (SELECT 1 FROM assignments a WHERE a.assignment_id = attempts.assignment_id
                     AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END)",
    )
        .bind(assignment_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .execute(&mut **transaction)
        .await?;
    if result.rows_affected() == 0 {
        return Err(classify_missing_current_attempt_tx(transaction, assignment_id).await?);
    }
    Ok(())
}

pub(super) async fn load_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<Attempt> {
    let row = sqlx::query(
        "SELECT assignment_id, ordinal, amendment_json, state, attempts.created_at, sealed_at
         FROM attempts JOIN assignments a USING (assignment_id)
         WHERE attempt_id = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END",
    )
        .bind(attempt_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(StoreError::AttemptNotFound(attempt_id))?;
    attempt_from_row(attempt_id, &row)
}

pub(super) async fn load_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Attempt> {
    load_current_attempt_for_tx(transaction, assignment_id, RecordAccess::Live).await
}

pub(super) async fn load_current_attempt_for_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    access: RecordAccess,
) -> StoreResult<Attempt> {
    let Some(row) = sqlx::query(
        "SELECT attempt_id, assignment_id, ordinal, amendment_json, state,
                attempts.created_at, sealed_at FROM attempts JOIN assignments a USING (assignment_id)
         WHERE assignment_id = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') IN (?, ?) ELSE 0 END
         ORDER BY ordinal DESC LIMIT 1",
    )
        .bind(assignment_id.to_string())
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(access.additional_version())
        .fetch_optional(&mut **transaction)
        .await?
    else {
        return Err(classify_missing_current_attempt_tx(transaction, assignment_id).await?);
    };
    let attempt_id = parse_persisted_id(&row.get::<String, _>("attempt_id"), "attempts.attempt_id")?;
    attempt_from_row(attempt_id, &row)
}

async fn classify_missing_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<StoreError> {
    let exists = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM assignments a WHERE assignment_id = ?
                       AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END)",
    )
    .bind(assignment_id.to_string())
    .bind(ASSIGNMENT_RECORD_VERSION)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(if exists {
        missing_current_attempt(assignment_id)
    } else {
        StoreError::AssignmentNotFound(assignment_id)
    })
}

pub(super) fn missing_current_attempt(assignment_id: AssignmentId) -> StoreError {
    StoreError::CorruptData(format!("assignment {assignment_id} has no current attempt"))
}

pub(super) async fn require_active_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<Attempt> {
    let attempt = load_attempt_tx(transaction, attempt_id).await?;
    require_loaded_active_current_attempt_tx(transaction, &attempt).await?;
    Ok(attempt)
}

pub(super) async fn require_loaded_active_current_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<()> {
    let current = load_current_attempt_tx(transaction, attempt.assignment_id).await?;
    if current.attempt_id != attempt.attempt_id
        || attempt.state != AttemptState::Active
        || attempt.sealed_at.is_some()
    {
        return Err(StoreError::AttemptNotActive(attempt.attempt_id));
    }
    Ok(())
}

pub(super) async fn insert_attempt(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO attempts (attempt_id, assignment_id, ordinal, amendment_json, state, created_at, sealed_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(attempt.attempt_id.to_string())
        .bind(attempt.assignment_id.to_string())
        .bind(i64::from(attempt.ordinal))
        .bind(attempt.amendment.as_ref().map(encode).transpose()?)
        .bind(encode(&attempt.state)?)
        .bind(encode(&attempt.created_at)?)
        .bind(attempt.sealed_at.map(|value| encode(&value)).transpose()?)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

const ATTEMPT_SEAL_STATE_MISMATCH: &str = "stored attempt state and seal timestamp disagree";

pub(super) fn attempt_state_from_row(
    attempt_id: AttemptId,
    row: &sqlx::sqlite::SqliteRow,
) -> StoreResult<(AttemptState, Option<chrono::DateTime<chrono::Utc>>)> {
    let state: AttemptState = decode(row.get::<String, _>("state").as_str())?;
    let sealed_at = row
        .get::<Option<String>, _>("sealed_at")
        .map(|value| decode(&value))
        .transpose()?;
    if state.is_terminal() != sealed_at.is_some() {
        return Err(StoreError::CorruptData(format!("attempt {attempt_id}: {ATTEMPT_SEAL_STATE_MISMATCH}")));
    }
    Ok((state, sealed_at))
}

pub(super) fn attempt_from_row(attempt_id: AttemptId, row: &sqlx::sqlite::SqliteRow) -> StoreResult<Attempt> {
    let (state, sealed_at) = attempt_state_from_row(attempt_id, row)?;
    Ok(Attempt {
        attempt_id,
        assignment_id: parse_persisted_id(
            &row.get::<String, _>("assignment_id"),
            "attempts.assignment_id",
        )?,
        ordinal: u8::try_from(row.get::<i64, _>("ordinal"))
            .map_err(|_| StoreError::CorruptData("attempt ordinal is out of range".to_string()))?,
        amendment: row
            .get::<Option<String>, _>("amendment_json")
            .map(|value| decode(&value))
            .transpose()?,
        state,
        created_at: decode(row.get::<String, _>("created_at").as_str())?,
        sealed_at,
    })
}

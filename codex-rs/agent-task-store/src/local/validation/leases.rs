//! Owns the lease of a running validation call until it settles or expires.

use super::super::*;

pub(in crate::local) async fn active_validation_leases_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    now: chrono::DateTime<Utc>,
) -> StoreResult<u32> {
    let active_owned_operation_count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM validation_calls
         WHERE attempt_id = ? AND status = ?
           AND julianday(json_extract(body_json, '$.evidence.lease_expires_at'))
               >= julianday(json_extract(?, '$'))",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&ValidationCallStatus::Running)?)
    .bind(encode(&now)?)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(u32::try_from(active_owned_operation_count).unwrap_or(u32::MAX))
}

pub(in crate::local) async fn cancel_expired_validation_leases_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    now: chrono::DateTime<Utc>,
) -> StoreResult<u32> {
    let expired_calls = sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM validation_calls
         WHERE attempt_id = ? AND status = ?
           AND (
               json_extract(body_json, '$.evidence.lease_expires_at') IS NULL
               OR julianday(json_extract(body_json, '$.evidence.lease_expires_at'))
                   < julianday(json_extract(?, '$'))
           )",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&ValidationCallStatus::Running)?)
    .bind(encode(&now)?)
    .fetch_all(&mut **transaction)
    .await?;
    let cancelled_expired_operation_count =
        u32::try_from(expired_calls.len()).unwrap_or(u32::MAX);
    for body in expired_calls {
        let mut call: ValidationCall = decode(&body)?;
        call.status = ValidationCallStatus::Cancelled;
        call.evidence.end_epoch = Some(0);
        call.evidence.lease_expires_at = None;
        call.recorded_at = now;
        sqlx::query(
            "UPDATE validation_calls SET body_json = ?, status = ?, recorded_at = ?
             WHERE call_id = ? AND attempt_id = ? AND status = ?",
        )
        .bind(encode(&call)?)
        .bind(encode(&call.status)?)
        .bind(encode(&call.recorded_at)?)
        .bind(&call.call_id)
        .bind(attempt_id.to_string())
        .bind(encode(&ValidationCallStatus::Running)?)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(cancelled_expired_operation_count)
}

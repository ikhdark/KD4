//! Owns the text encoding of values stored in task-store columns.

use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::Digest;
use sha2::Sha256;
use sqlx::Row;

use crate::StoreError;
use crate::StoreResult;

pub(super) fn parse_persisted_id<T>(value: &str, column: &str) -> StoreResult<T>
where
    T: std::str::FromStr<Err = StoreError>,
{
    value
        .parse()
        .map_err(|_| StoreError::CorruptData(format!("invalid UUIDv7 in {column}")))
}

pub(super) fn hash_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub(super) fn encode<T: Serialize + ?Sized>(value: &T) -> StoreResult<String> {
    Ok(serde_json::to_string(value)?)
}

pub(super) fn decode_body<T: DeserializeOwned>(row: sqlx::sqlite::SqliteRow) -> StoreResult<T> {
    decode(row.try_get("body_json")?)
}

pub(super) fn decode<T: DeserializeOwned>(value: &str) -> StoreResult<T> {
    Ok(serde_json::from_str(value)?)
}

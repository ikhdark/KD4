//! Owns how saved instruction sources are written: as text, and as byte numbers
//! only when a source is not UTF-8. Records from before this have byte numbers.

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;

#[derive(Deserialize)]
#[serde(untagged)]
enum Saved {
    Text(String),
    Bytes(Vec<u8>),
}

pub(super) fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    match std::str::from_utf8(data) {
        Ok(text) => serializer.serialize_str(text),
        Err(_) => data.serialize(serializer),
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    Ok(match Saved::deserialize(deserializer)? {
        Saved::Text(text) => text.into_bytes(),
        Saved::Bytes(bytes) => bytes,
    })
}

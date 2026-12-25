//! Owns the pagination position of a thread listing.

use std::io;

use codex_protocol::ThreadId;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Pagination cursor identifying the last item in a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    ts: OffsetDateTime,
    id: Option<ThreadId>,
}

impl Cursor {
    pub fn timestamp(&self) -> OffsetDateTime {
        self.ts
    }

    pub(crate) fn thread_id(&self) -> Option<ThreadId> {
        self.id
    }
}

impl serde::Serialize for Cursor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let ts_str = self
            .ts
            .format(&Rfc3339)
            .map_err(|e| serde::ser::Error::custom(format!("format error: {e}")))?;
        match self.id {
            Some(id) => serializer.serialize_str(&format!("{ts_str}|{id}")),
            None => serializer.serialize_str(&ts_str),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Cursor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_cursor(&s).ok_or_else(|| serde::de::Error::custom("invalid cursor"))
    }
}

impl TryFrom<codex_state::Anchor> for Cursor {
    type Error = io::Error;

    fn try_from(anchor: codex_state::Anchor) -> io::Result<Self> {
        let nanos = i128::from(anchor.ts.timestamp()) * 1_000_000_000
            + i128::from(anchor.ts.timestamp_subsec_nanos());
        let ts = OffsetDateTime::from_unix_timestamp_nanos(nanos)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if !(0..=9999).contains(&ts.year()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "thread listing cursor timestamp is outside the RFC 3339 year range",
            ));
        }
        Ok(Self { ts, id: anchor.id })
    }
}

/// Pagination cursor token format: an RFC3339 timestamp with an optional thread ID tie-breaker.
pub fn parse_cursor(token: &str) -> Option<Cursor> {
    let (timestamp, id) = match token.rsplit_once('|') {
        Some((timestamp, id)) => (timestamp, Some(ThreadId::from_string(id).ok()?)),
        None => (token, None),
    };

    let ts = OffsetDateTime::parse(timestamp, &Rfc3339).ok()?;
    Some(Cursor { ts, id })
}

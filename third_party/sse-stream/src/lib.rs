//! Server-sent event streams and HTTP body adapters.

// reference: https://html.spec.whatwg.org/multipage/server-sent-events.html

mod body;
mod stream;

use std::time::Duration;

pub use body::*;
pub use stream::*;

/// An SSE block containing application data and/or control fields.
///
/// Data line endings (LF, CRLF, and CR) are serialized as separate fields and
/// decode to LF. Use [`Sse::try_into_bytes`] to handle invalid metadata without
/// panicking.
#[derive(Default, Debug, PartialEq, Eq, Hash, Clone)]
pub struct Sse {
    pub event: Option<String>,
    pub data: Option<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
}

impl Sse {
    pub fn is_event(&self) -> bool {
        self.event.is_some()
    }
    pub fn is_message(&self) -> bool {
        self.event.is_none()
    }
    pub fn event(mut self, event: impl Into<String>) -> Self {
        self.event = Some(event.into());
        self
    }
    pub fn data(mut self, data: impl Into<String>) -> Self {
        self.data = Some(data.into());
        self
    }
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
    pub fn retry(mut self, retry: u64) -> Self {
        self.retry = Some(retry);
        self
    }
    pub fn retry_duration(mut self, retry: Duration) -> Self {
        self.retry = Some(retry.as_millis() as u64);
        self
    }
}

/// Write each logical line as its own field or comment, including an empty
/// final line when the input ends in a line break.
fn write_sse_lines(bytes: &mut Vec<u8>, prefix: &[u8], mut text: &str) {
    loop {
        let line_end = text.find(['\r', '\n']).unwrap_or(text.len());
        let (line, remainder) = text.split_at(line_end);
        bytes.extend_from_slice(prefix);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        if remainder.is_empty() {
            break;
        }
        text = remainder.strip_prefix("\r\n").unwrap_or(&remainder[1..]);
    }
}

/// Metadata that cannot be serialized as a single SSE field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SseEncodeError {
    /// The event name contains CR or LF.
    InvalidEventName,
    /// The event ID contains CR, LF, or NUL.
    InvalidId,
}

impl std::fmt::Display for SseEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEventName => f.write_str("SSE event name must not contain CR or LF"),
            Self::InvalidId => f.write_str("SSE ID must not contain CR, LF, or NUL"),
        }
    }
}

impl std::error::Error for SseEncodeError {}

impl Sse {
    /// Serialize one SSE block.
    ///
    /// Returns an error if the event name contains CR or LF, or if the event
    /// ID contains CR, LF, or NUL. Data may contain line endings.
    pub fn try_into_bytes(self) -> Result<bytes::Bytes, SseEncodeError> {
        if self
            .event
            .as_ref()
            .is_some_and(|event| event.contains(['\r', '\n']))
        {
            return Err(SseEncodeError::InvalidEventName);
        }
        if self
            .id
            .as_ref()
            .is_some_and(|id| id.contains(['\r', '\n', '\0']))
        {
            return Err(SseEncodeError::InvalidId);
        }

        let mut bytes = Vec::new();
        if let Some(event) = self.event {
            bytes.extend_from_slice(b"event: ");
            bytes.extend_from_slice(event.as_bytes());
            bytes.push(b'\n');
        }
        if let Some(data) = self.data {
            write_sse_lines(&mut bytes, b"data: ", &data);
        }
        if let Some(id) = self.id {
            bytes.extend_from_slice(b"id: ");
            bytes.extend_from_slice(id.as_bytes());
            bytes.push(b'\n');
        }
        if let Some(retry) = self.retry {
            bytes.extend_from_slice(b"retry: ");
            bytes.extend(retry.to_string().as_bytes());
            bytes.push(b'\n');
        }
        bytes.push(b'\n');
        Ok(bytes.into())
    }
}

impl From<Sse> for bytes::Bytes {
    /// Panics on invalid metadata. See [`Sse::try_into_bytes`] for details.
    fn from(val: Sse) -> Self {
        val.try_into_bytes()
            .unwrap_or_else(|error| panic!("{error}"))
    }
}

#[cfg(not(feature = "std"))]
use alloc::string::{String, ToString};

use crate::Event;
use core::mem;
use core::time::Duration;

#[derive(Default)]
pub(crate) struct Parser {
    started: bool,
    skip_lf: bool,
    block: Block,
    line: Line,
    last_event_id: String,
    retry_delay: Option<Duration>,
    #[cfg(test)]
    pub(crate) scanned_bytes: usize,
}

#[derive(Default)]
struct Block {
    event: String,
    data: String,
    id: Option<String>,
    retry: Option<Duration>,
}

enum Line {
    // No recognized name is longer than five ASCII bytes. Do not buffer the
    // remainder of an unknown field or a comment, even across chunks.
    Name { bytes: [u8; 5], len: usize },
    Value { field: Field, skip_space: bool },
}

impl Default for Line {
    fn default() -> Self {
        Self::Name {
            bytes: [0; 5],
            len: 0,
        }
    }
}

enum Field {
    Event,
    Data,
    Id(Option<String>),
    Retry { millis: Option<u64>, nonempty: bool },
    Ignored,
}

impl Field {
    fn start(name: &[u8], block: &mut Block) -> Self {
        match name {
            b"event" => {
                block.event.clear();
                Self::Event
            }
            b"data" => Self::Data,
            b"id" => Self::Id(Some(String::new())),
            b"retry" => Self::Retry {
                millis: Some(0),
                nonempty: false,
            },
            _ => Self::Ignored,
        }
    }

    fn append(&mut self, value: &str, block: &mut Block) {
        match self {
            Self::Event => block.event.push_str(value),
            Self::Data => block.data.push_str(value),
            Self::Id(id) => {
                if let Some(text) = id {
                    if value.contains('\0') {
                        *id = None;
                    } else {
                        text.push_str(value);
                    }
                }
            }
            Self::Retry { millis, nonempty } => {
                *nonempty |= !value.is_empty();
                *millis = millis.and_then(|initial| {
                    value.bytes().try_fold(initial, |num, byte| {
                        if !byte.is_ascii_digit() {
                            return None;
                        }
                        num.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
                    })
                });
            }
            Self::Ignored => {}
        }
    }

    fn finish(self, block: &mut Block, retry_delay: &mut Option<Duration>) {
        match self {
            Self::Data => block.data.push('\n'),
            Self::Id(Some(id)) => block.id = Some(id),
            Self::Retry {
                millis: Some(millis),
                nonempty: true,
            } => {
                let delay = Some(Duration::from_millis(millis));
                *retry_delay = delay;
                block.retry = delay;
            }
            _ => {}
        }
    }
}

impl Line {
    fn append(&mut self, mut text: &str, block: &mut Block) {
        if text.is_empty() {
            return;
        }
        if let Self::Name { bytes, len } = self {
            let room = bytes.len() - *len;
            let prefix = &text.as_bytes()[..text.len().min(room + 1)];
            if let Some(colon) = prefix.iter().position(|&b| b == b':') {
                bytes[*len..*len + colon].copy_from_slice(&prefix[..colon]);
                let field = Field::start(&bytes[..*len + colon], block);
                *self = Self::Value {
                    field,
                    skip_space: true,
                };
                text = &text[colon + 1..];
            } else if text.len() > room {
                *self = Self::Value {
                    field: Field::Ignored,
                    skip_space: false,
                };
                return;
            } else {
                bytes[*len..*len + text.len()].copy_from_slice(text.as_bytes());
                *len += text.len();
                return;
            }
        }
        if let Self::Value { field, skip_space } = self {
            if !text.is_empty() && mem::take(skip_space) {
                text = text.strip_prefix(' ').unwrap_or(text);
            }
            field.append(text, block);
        }
    }
}

impl Parser {
    pub(crate) fn set_last_event_id(&mut self, id: String) {
        self.last_event_id = id;
        self.block.id = None;
    }

    pub(crate) fn last_event_id(&self) -> &str {
        &self.last_event_id
    }

    pub(crate) fn retry_delay(&self) -> Option<Duration> {
        self.retry_delay
    }

    pub(crate) fn discard_pending(&mut self) {
        self.block = Block::default();
        self.line = Line::default();
    }

    /// Process a UTF-8 fragment, returning the prefix consumed and at most one event.
    pub(crate) fn consume(&mut self, text: &str) -> (usize, Option<Event>) {
        let mut rest = text;
        if !self.started && !rest.is_empty() {
            self.started = true;
            rest = rest.strip_prefix('\u{feff}').unwrap_or(rest);
        }
        while !rest.is_empty() {
            if mem::take(&mut self.skip_lf) {
                if let Some(after_lf) = rest.strip_prefix('\n') {
                    rest = after_lf;
                    continue;
                }
            }
            let terminator = rest.bytes().position(|byte| matches!(byte, b'\r' | b'\n'));
            #[cfg(test)]
            {
                self.scanned_bytes += terminator.map_or(rest.len(), |pos| pos + 1);
            }
            let len = terminator.unwrap_or(rest.len());
            self.line.append(&rest[..len], &mut self.block);
            let Some(pos) = terminator else {
                return (text.len(), None);
            };
            // CR terminates the line immediately. A following LF belongs to
            // that terminator even if the source or consumer yields in between.
            self.skip_lf = rest.as_bytes()[pos] == b'\r';
            rest = &rest[pos + 1..];
            if let Some(event) = self.finish_line() {
                return (text.len() - rest.len(), Some(event));
            }
        }
        (text.len(), None)
    }

    fn finish_line(&mut self) -> Option<Event> {
        let field = match mem::take(&mut self.line) {
            Line::Name { len: 0, .. } => return self.dispatch(),
            Line::Name { bytes, len } => Field::start(&bytes[..len], &mut self.block),
            Line::Value { field, .. } => field,
        };
        field.finish(&mut self.block, &mut self.retry_delay);
        None
    }

    fn dispatch(&mut self) -> Option<Event> {
        let Block {
            event,
            mut data,
            id,
            retry,
        } = mem::take(&mut self.block);
        // Publish ID on every completed block, including blocks with no data.
        if let Some(id) = id {
            self.last_event_id = id;
        }
        if data.pop().is_none() {
            return None;
        }
        Some(Event {
            event: if event.is_empty() {
                "message".to_string()
            } else {
                event
            },
            data,
            id: self.last_event_id.clone(),
            retry,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_releases_incomplete_lines_and_events_but_keeps_control_state() {
        let mut parser = Parser::default();
        let text = format!(
            "id:visible\nretry:10\n\nid:uncommitted\ndata:{}\nevent:{}\nid:{}",
            "a".repeat(8192),
            "b".repeat(8192),
            "c".repeat(8192)
        );
        assert_eq!(parser.consume(&text), (text.len(), None));
        assert!(parser.block.data.capacity() >= 8192);
        assert!(parser.block.event.capacity() >= 8192);
        assert!(matches!(
            &parser.line,
            Line::Value {
                field: Field::Id(Some(partial)),
                ..
            } if partial.capacity() >= 8192
        ));
        parser.discard_pending();
        assert_eq!(parser.block.data.capacity(), 0);
        assert_eq!(parser.block.event.capacity(), 0);
        assert!(parser.block.id.is_none());
        assert!(matches!(parser.line, Line::Name { len: 0, .. }));
        assert_eq!(parser.last_event_id(), "visible");
        assert_eq!(parser.retry_delay(), Some(Duration::from_millis(10)));
    }
}

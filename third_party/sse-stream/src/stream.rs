use std::{
    collections::VecDeque,
    num::ParseIntError,
    str::Utf8Error,
    task::{ready, Context, Poll},
};

use crate::Sse;
use bytes::{Buf, Bytes};
use futures_util::{stream::MapOk, Stream, TryStreamExt};
use http_body::{Body, Frame};
use http_body_util::{BodyDataStream, StreamBody};

const BOM_HEADER: &[u8] = b"\xEF\xBB\xBF";
/// The most new body bytes one poll admits to the parser.
const POLL_BYTES: usize = 64 * 1024;

struct ParserState {
    parsed: VecDeque<Sse>,
    current: Option<Sse>,
    unfinished_line: Vec<u8>,
    skip_leading_lf: bool,
    first_line: bool,
    // A parse error found after complete events in the same body frame.
    pending_error: Option<Error>,
    failed: bool,
    #[cfg(feature = "tracing")]
    parsed_bytes: u64,
}

impl Default for ParserState {
    fn default() -> Self {
        Self {
            parsed: VecDeque::new(),
            current: None,
            unfinished_line: Vec::new(),
            skip_leading_lf: false,
            first_line: true,
            pending_error: None,
            failed: false,
            #[cfg(feature = "tracing")]
            parsed_bytes: 0,
        }
    }
}

pin_project_lite::pin_project! {
    /// Parses server-sent events from an HTTP body.
    ///
    /// A structural parse error is terminal: complete events preceding it are
    /// delivered first, then the error, then the stream ends. Body errors are
    /// forwarded without imposing this terminal parser state.
    pub struct SseStream<B: Body> {
        #[pin]
        body: BodyDataStream<B>,
        parser: ParserState,
        // Keep the unparsed remainder without imposing B::Data's auto traits on the stream.
        // Buf::copy_to_bytes can retain Bytes without copying, as in the normal HTTP path.
        frame: Option<Bytes>,
    }
}

pub type ByteStreamBody<S, D> = StreamBody<MapOk<S, fn(D) -> Frame<D>>>;
impl<E, S, D> SseStream<ByteStreamBody<S, D>>
where
    S: Stream<Item = Result<D, E>>,
    E: std::error::Error,
    D: Buf,
    StreamBody<ByteStreamBody<S, D>>: Body,
{
    /// Alias of [`from_bytes_stream`](Self::from_bytes_stream).
    #[deprecated(
        since = "0.2.4",
        note = "It's a typo, use `from_bytes_stream` instead. This method will be removed in 0.3.0"
    )]
    pub fn from_byte_stream(stream: S) -> Self {
        Self::from_bytes_stream(stream)
    }

    /// Create a new [`SseStream`] from a stream of [`Bytes`](bytes::Bytes).
    ///
    /// This is useful when you interact with clients don't provide response body directly like reqwest.
    pub fn from_bytes_stream(stream: S) -> Self {
        let stream = stream.map_ok(http_body::Frame::data as fn(D) -> Frame<D>);
        let body = StreamBody::new(stream);
        Self {
            body: BodyDataStream::new(body),
            parser: ParserState::default(),
            frame: None,
        }
    }
}

impl<B: Body> SseStream<B> {
    /// Create a new [`SseStream`] from a [`Body`].
    pub fn new(body: B) -> Self {
        Self {
            body: BodyDataStream::new(body),
            parser: ParserState::default(),
            frame: None,
        }
    }
}

pub enum Error {
    Body(Box<dyn std::error::Error + Send + Sync>),
    InvalidLine,
    DuplicatedEventLine,
    DuplicatedIdLine,
    DuplicatedRetry,
    Utf8Parse(Utf8Error),
    IntParse(ParseIntError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Body(e) => write!(f, "body error: {}", e),
            Error::InvalidLine => write!(f, "invalid line"),
            Error::DuplicatedEventLine => write!(f, "duplicated event line"),
            Error::DuplicatedIdLine => write!(f, "duplicated id line"),
            Error::DuplicatedRetry => write!(f, "duplicated retry line"),
            Error::Utf8Parse(e) => write!(f, "utf8 parse error: {}", e),
            Error::IntParse(e) => write!(f, "int parse error: {}", e),
        }
    }
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Body(e) => write!(f, "Body({:?})", e),
            Error::InvalidLine => write!(f, "InvalidLine"),
            Error::DuplicatedEventLine => write!(f, "DuplicatedEventLine"),
            Error::DuplicatedIdLine => write!(f, "DuplicatedIdLine"),
            Error::DuplicatedRetry => write!(f, "DuplicatedRetry"),
            Error::Utf8Parse(e) => write!(f, "Utf8Parse({:?})", e),
            Error::IntParse(e) => write!(f, "IntParse({:?})", e),
        }
    }
}

impl std::error::Error for Error {
    fn description(&self) -> &str {
        match self {
            Error::Body(_) => "body error",
            Error::InvalidLine => "invalid line",
            Error::DuplicatedEventLine => "duplicated event line",
            Error::DuplicatedIdLine => "duplicated id line",
            Error::DuplicatedRetry => "duplicated retry line",
            Error::Utf8Parse(_) => "utf8 parse error",
            Error::IntParse(_) => "int parse error",
        }
    }

    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Body(e) => Some(e.as_ref()),
            Error::Utf8Parse(e) => Some(e),
            Error::IntParse(e) => Some(e),
            _ => None,
        }
    }
}

impl ParserState {
    fn parse_line(&mut self, mut line: &[u8]) -> Result<(), Error> {
        if self.first_line {
            self.first_line = false;
            line = line.strip_prefix(BOM_HEADER).unwrap_or(line);
        }

        if line.is_empty() {
            if let Some(sse) = self.current.take() {
                self.parsed.push_back(sse);
            }
            return Ok(());
        }

        // A line without a colon is a field name with an empty value.
        let (field_name, field_value) = match line.iter().position(|byte| *byte == b':') {
            Some(colon_index) => (&line[..colon_index], &line[colon_index + 1..]),
            None => (line, &line[line.len()..]),
        };
        let field_value = field_value.strip_prefix(b" ").unwrap_or(field_value);

        match field_name {
            b"data" => {
                let data_line = std::str::from_utf8(field_value).map_err(Error::Utf8Parse)?;
                let event = self.current.get_or_insert_default();
                if let Some(data) = event.data.as_mut() {
                    data.push('\n');
                    data.push_str(data_line);
                } else {
                    event.data = Some(data_line.to_owned());
                }
            }
            b"event" => {
                let event_value = std::str::from_utf8(field_value).map_err(Error::Utf8Parse)?;
                // A later `event` line replaces an earlier one.
                self.current.get_or_insert_default().event = Some(event_value.to_owned());
            }
            b"id" => {
                // Per spec: if the id field value contains U+0000 NULL,
                // the entire field MUST be ignored.
                if field_value.contains(&0_u8) {
                    #[cfg(feature = "tracing")]
                    tracing::warn!("id field contains NULL byte, ignoring per spec");
                    return Ok(());
                }
                let id_value = std::str::from_utf8(field_value).map_err(Error::Utf8Parse)?;
                // A later `id` line replaces an earlier one.
                self.current.get_or_insert_default().id = Some(id_value.to_owned());
            }
            b"retry" => {
                let value = std::str::from_utf8(field_value).map_err(Error::Utf8Parse)?;
                // Ignore invalid delay syntax, but still report malformed UTF-8.
                if value.bytes().all(|byte| byte.is_ascii_digit()) {
                    if let Ok(retry_value) = value.parse::<u64>() {
                        self.current.get_or_insert_default().retry = Some(retry_value);
                    }
                }
            }
            b"" => {
                // Comments are ignored without decoding their contents.
                #[cfg(feature = "tracing")]
                tracing::debug!("sse comment line");
            }
            _ => {
                // Unknown fields are ignored.
                #[cfg(feature = "tracing")]
                tracing::debug!("ignoring unknown sse field");
            }
        }

        Ok(())
    }

    fn parse_complete_line(&mut self, line: &[u8]) -> Result<(), Error> {
        // Fast path to avoid copy overhead if we don't have anything buffered.
        if self.unfinished_line.is_empty() {
            self.parse_line(line)
        } else {
            let mut complete_line = std::mem::take(&mut self.unfinished_line);
            complete_line.extend_from_slice(line);
            let result = self.parse_line(&complete_line);
            // Reuse the unfinished line buffer.
            complete_line.clear();
            self.unfinished_line = complete_line;
            result
        }
    }

    fn parse_chunk(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        #[cfg(feature = "tracing")]
        let chunk_len = bytes.len();
        if self.skip_leading_lf {
            self.skip_leading_lf = false;
            if bytes[0] == b'\n' {
                bytes = &bytes[1..];
            }
        }

        while !bytes.is_empty() {
            let Some(line_end) = bytes.iter().position(|byte| matches!(*byte, b'\n' | b'\r'))
            else {
                self.unfinished_line.extend_from_slice(bytes);
                return Ok(());
            };

            #[cfg(feature = "tracing")]
            let buffered_len = self.unfinished_line.len();
            if let Err(error) = self.parse_complete_line(&bytes[..line_end]) {
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    parser_policy = "ignore-comments/terminal-structural-error-v1",
                    error = %error,
                    line_byte_offset = self.parsed_bytes.saturating_sub(buffered_len as u64)
                        .saturating_add((chunk_len - bytes.len()) as u64),
                    completion = "terminal_parse_error",
                    "malformed SSE line"
                );
                return Err(error);
            }

            let delimiter = bytes[line_end];
            bytes = &bytes[line_end + 1..];
            if delimiter == b'\r' {
                if bytes.first() == Some(&b'\n') {
                    bytes = &bytes[1..];
                } else if bytes.is_empty() {
                    self.skip_leading_lf = true;
                }
            }
        }

        Ok(())
    }

    // None means the frame ended without an event; the caller may poll the next frame.
    fn poll_frame(
        &mut self,
        mut data: impl Buf,
        frame: &mut Option<Bytes>,
        budget: &mut usize,
        cx: &mut Context<'_>,
    ) -> Option<Poll<Result<Sse, Error>>> {
        while data.has_remaining() {
            if *budget == 0 {
                *frame = Some(data.copy_to_bytes(data.remaining()));
                cx.waker().wake_by_ref();
                return Some(Poll::Pending);
            }
            let bytes = data.chunk();
            debug_assert!(
                !bytes.is_empty(),
                "Buf::chunk returned an empty slice with bytes remaining"
            );
            let size = bytes.len().min(*budget);
            if let Err(error) = self.parse_chunk(&bytes[..size]) {
                // Events completed before the malformed line come first.
                // Discard the corrupt event and rest of the frame. Never
                // parse another frame on this logical stream.
                self.failed = true;
                self.current = None;
                self.unfinished_line = Vec::new();
                self.skip_leading_lf = false;
                let Some(sse) = self.parsed.pop_front() else {
                    return Some(Poll::Ready(Err(error)));
                };
                self.pending_error = Some(error);
                return Some(Poll::Ready(Ok(sse)));
            }
            #[cfg(feature = "tracing")]
            {
                self.parsed_bytes = self.parsed_bytes.saturating_add(size as u64);
            }
            data.advance(size);
            *budget -= size;
            if let Some(sse) = self.parsed.pop_front() {
                if data.has_remaining() {
                    *frame = Some(data.copy_to_bytes(data.remaining()));
                }
                return Some(Poll::Ready(Ok(sse)));
            }
        }
        None
    }
}

impl<B: Body> Stream for SseStream<B>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Sse, Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut this = self.as_mut().project();
        if let Some(sse) = this.parser.parsed.pop_front() {
            return Poll::Ready(Some(Ok(sse)));
        }
        if let Some(error) = this.parser.pending_error.take() {
            return Poll::Ready(Some(Err(error)));
        }
        if this.parser.failed {
            return Poll::Ready(None);
        }
        // Comment-only, empty or partial-line chunks may produce no SSE item.
        // Do not monopolize a caller's poll when such a body is always ready,
        // or when one of its frames is large.
        let mut budget = POLL_BYTES;
        for _ in 0..64 {
            let progress = match this.frame.take() {
                Some(data) => this.parser.poll_frame(data, this.frame, &mut budget, cx),
                None => match ready!(this.body.as_mut().poll_next(cx)) {
                    Some(Err(error)) => {
                        return Poll::Ready(Some(Err(Error::Body(Box::new(error)))))
                    }
                    None => return Poll::Ready(None),
                    Some(Ok(data)) => this.parser.poll_frame(data, this.frame, &mut budget, cx),
                },
            };
            if let Some(progress) = progress {
                return progress.map(Some);
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use bytes::Bytes;
    use futures_util::{stream, task::ArcWake};

    use super::*;

    struct WakeCounter(AtomicUsize);
    impl ArcWake for WakeCounter {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn large_body_frame_yields_without_losing_events_in_its_tail() {
        let first = Bytes::from_static(b"data: first\r\n\r");
        let mut tail = b"\n".to_vec();
        // One valid body frame can contain more bytes than a poll's budget.
        // End the final comment with CR to exercise CRLF across Buf segments.
        for _ in 0..8_192 {
            tail.extend_from_slice(b": keepalive\r\n");
        }
        tail.extend_from_slice(b": end\r");
        let last = Bytes::from_static(b"\ndata: liveness\r\n\r\ndata: last\n\n");
        let data = first.chain(Bytes::from(tail)).chain(last);
        let source = stream::iter([Ok::<_, std::io::Error>(data)]);
        let mut sse = std::pin::pin!(SseStream::from_bytes_stream(source));
        let wakes = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = futures_util::task::waker_ref(&wakes);
        let mut cx = Context::from_waker(&waker);

        let Poll::Ready(Some(Ok(first))) = sse.as_mut().poll_next(&mut cx) else {
            panic!("the first event was held back by later comments");
        };
        assert_eq!(first.data.as_deref(), Some("first"));
        assert!(sse.as_mut().poll_next(&mut cx).is_pending());
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        for expected in ["liveness", "last"] {
            let Poll::Ready(Some(Ok(event))) = sse.as_mut().poll_next(&mut cx) else {
                panic!("missing event after resuming a body frame");
            };
            assert_eq!(event.data.as_deref(), Some(expected));
        }
        assert!(matches!(sse.as_mut().poll_next(&mut cx), Poll::Ready(None)));
    }

    fn collect(input: &'static [u8]) -> Vec<Result<Sse, Error>> {
        let source = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(input))]);
        let mut sse = std::pin::pin!(SseStream::from_bytes_stream(source));
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut items = Vec::new();
        while let Poll::Ready(Some(item)) = sse.as_mut().poll_next(&mut cx) {
            items.push(item);
        }
        items
    }

    #[test]
    fn spec_valid_lines_are_events_not_errors() {
        // The first three events are the example stream from the specification.
        let events = collect(
            b": test stream\n\ndata: first event\nid: 1\n\ndata:second event\nid\n\ndata:  third event\n\n\
              foo: bar\nevent: a\nevent: b\nid: 1\nid: 2\nretry: abc\nretry: 5\nretry: 6\ndata\n\n\
              retry: +7\nretry:  7\nretry:\nretry: 99999999999999999999\nretry: 1.5\ndata: plain\n\n",
        )
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                Sse::default().data("first event").id("1"),
                Sse::default().data("second event").id(""),
                Sse::default().data(" third event"),
                Sse::default().event("b").id("2").retry(6).data(""),
                Sse::default().data("plain"),
            ]
        );
    }

    #[test]
    fn complete_events_precede_a_parse_error_in_the_same_frame() {
        let items = collect(b"data: a\n\ndata: b\n\ndata: \xff\n\ndata: c\n\n");
        // The rest of the frame after the malformed line is dropped.
        let [Ok(a), Ok(b), Err(Error::Utf8Parse(_))] = &items[..] else {
            panic!("{items:?}");
        };
        assert_eq!(a.data.as_deref(), Some("a"));
        assert_eq!(b.data.as_deref(), Some("b"));
    }

    #[test]
    fn ready_comments_yield_without_losing_the_following_event() {
        let reads = AtomicUsize::new(0);
        let source = stream::poll_fn(|_| {
            let next = match reads.fetch_add(1, Ordering::Relaxed) {
                0..128 => Some(Bytes::from_static(b": keepalive\n")),
                128 => Some(Bytes::from_static(b"data: live\n\n")),
                _ => None,
            };
            Poll::Ready(next.map(Ok::<_, std::io::Error>))
        });
        let mut sse = std::pin::pin!(SseStream::from_bytes_stream(source));
        let wakes = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = futures_util::task::waker_ref(&wakes);
        let mut cx = Context::from_waker(&waker);
        assert!(sse.as_mut().poll_next(&mut cx).is_pending());
        assert!(reads.load(Ordering::Relaxed) < 128);
        assert!(sse.as_mut().poll_next(&mut cx).is_pending());
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        let Poll::Ready(Some(Ok(event))) = sse.as_mut().poll_next(&mut cx) else {
            panic!("missing SSE event after comments");
        };
        assert_eq!(event.data.as_deref(), Some("live"));
    }
}

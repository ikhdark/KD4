#[cfg(not(feature = "std"))]
use alloc::string::{FromUtf8Error, String, ToString};

#[cfg(feature = "std")]
use std::string::FromUtf8Error;

use crate::event::Event;
use crate::parser::Parser;
use crate::utf8_stream::Utf8Decoder;
use core::fmt;
use core::pin::Pin;
use core::time::Duration;
use futures_core::stream::Stream;
use futures_core::task::{Context, Poll};
use nom::error::Error as NomError;
use pin_project_lite::pin_project;

// Cap both source polling (including empty chunks) and input bytes processed
// per call. Retain the upstream chunk itself instead of copying/decoding its
// entire contents before the cooperative budget can take effect.
const POLL_CHUNKS: usize = 64;
const POLL_BYTES: usize = 64 * 1024;

pin_project! {
    /// A stream of events parsed from byte chunks.
    pub struct EventStream<S: Stream> {
        #[pin]
        stream: S,
        state: State<S::Item>,
    }
}

struct State<T> {
    parser: Parser,
    decoder: Utf8Decoder,
    input: Option<T>,
    input_pos: usize,
    decoded: String,
    decoded_pos: usize,
    decode_error: Option<FromUtf8Error>,
    terminated: bool,
}

impl<T> State<T> {
    fn terminate(&mut self) {
        self.terminated = true;
        self.input = None;
        self.decoded = String::new();
        self.parser.discard_pending();
    }
}

impl<S: Stream> EventStream<S> {
    /// Initialize the EventStream with a Stream.
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            state: State {
                parser: Parser::default(),
                decoder: Utf8Decoder::default(),
                input: None,
                input_pos: 0,
                decoded: String::new(),
                decoded_pos: 0,
                decode_error: None,
                terminated: false,
            },
        }
    }

    /// Set the retained event ID, replacing any ID from an uncommitted block.
    /// Useful for seeding the stream with a previous connection's last event ID.
    pub fn set_last_event_id(&mut self, id: impl Into<String>) {
        self.state.parser.set_last_event_id(id.into());
    }

    /// Get the last committed event ID, including ID-only blocks.
    pub fn last_event_id(&self) -> &str {
        self.state.parser.last_event_id()
    }

    /// Get the latest valid reconnection delay, if one has been received.
    ///
    /// A complete `retry` line updates this even if its block has no data or
    /// never terminates. The stream does not perform reconnections itself.
    pub fn retry_delay(&self) -> Option<Duration> {
        self.state.parser.retry_delay()
    }
}

/// Error thrown while parsing an event line
#[derive(Debug, PartialEq)]
pub enum EventStreamError<E> {
    /// Source stream is not valid UTF-8. This error terminates the stream.
    Utf8(FromUtf8Error),
    /// Source stream is not a valid EventStream (retained for compatibility).
    Parser(NomError<String>),
    /// Underlying source stream error
    Transport(E),
}

impl<E> From<NomError<&str>> for EventStreamError<E> {
    fn from(err: NomError<&str>) -> Self {
        EventStreamError::Parser(NomError::new(err.input.to_string(), err.code))
    }
}

impl<E> fmt::Display for EventStreamError<E>
where
    E: fmt::Display,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utf8(err) => f.write_fmt(format_args!("UTF8 error: {}", err)),
            Self::Parser(err) => f.write_fmt(format_args!("Parse error: {}", err)),
            Self::Transport(err) => f.write_fmt(format_args!("Transport error: {}", err)),
        }
    }
}

#[cfg(feature = "std")]
impl<E> std::error::Error for EventStreamError<E> where E: fmt::Display + fmt::Debug + Send + Sync {}

// Slice at a UTF-8 boundary when this poll's parse budget is smaller than
// the decoded fragment. The next poll resumes at that boundary.
fn consume_fragment(parser: &mut Parser, text: &str, budget: usize) -> (usize, Option<Event>) {
    let mut end = budget.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    parser.consume(&text[..end])
}

impl<S, B, E> Stream for EventStream<S>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
{
    type Item = Result<Event, EventStreamError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        let state = this.state;
        if state.terminated {
            return Poll::Ready(None);
        }

        let (mut source_polls, mut decode_bytes, mut parse_bytes) =
            (POLL_CHUNKS, POLL_BYTES, POLL_BYTES);
        loop {
            if state.decoded_pos < state.decoded.len() {
                let (n, event) = consume_fragment(
                    &mut state.parser,
                    &state.decoded[state.decoded_pos..],
                    parse_bytes,
                );
                if n == 0 {
                    break;
                }
                state.decoded_pos += n;
                parse_bytes -= n;
                if let Some(event) = event {
                    return Poll::Ready(Some(Ok(event)));
                }
                continue;
            }

            if let Some(error) = state.decode_error.take() {
                state.terminate();
                return Poll::Ready(Some(Err(EventStreamError::Utf8(error))));
            }

            if decode_bytes == 0 || parse_bytes == 0 {
                break;
            }

            if let Some(Ok(chunk)) = &state.input {
                let bytes = chunk.as_ref();
                let end = state.input_pos + decode_bytes.min(bytes.len() - state.input_pos);
                state.decoded.clear();
                state.decoded_pos = 0;
                let fragment = &bytes[state.input_pos..end];
                let decoded = state.decoder.decode_borrowed(fragment, &mut state.decoded);
                let first_event = match decoded {
                    Ok(Some(text)) => {
                        // The Responses client usually supplies one complete event
                        // per chunk. Only copy text that must outlive this borrow.
                        let (n, event) = consume_fragment(&mut state.parser, text, parse_bytes);
                        parse_bytes -= n;
                        state.decoded.push_str(&text[n..]);
                        event
                    }
                    Ok(None) => None,
                    Err(error) => {
                        state.decode_error = Some(error);
                        None
                    }
                };
                decode_bytes -= fragment.len();
                if end == bytes.len() || state.decode_error.is_some() {
                    state.input = None;
                } else {
                    state.input_pos = end;
                }
                if let Some(event) = first_event {
                    return Poll::Ready(Some(Ok(event)));
                }
                continue;
            }

            if source_polls == 0 {
                break;
            }
            source_polls -= 1;
            match this.stream.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    state.input = Some(Ok(bytes));
                    state.input_pos = 0;
                }
                Poll::Ready(Some(Err(error))) => {
                    // Stream implementations may yield more items after a
                    // transport error. Preserve partial decoder/parser state.
                    return Poll::Ready(Some(Err(EventStreamError::Transport(error))));
                }
                Poll::Ready(None) => {
                    let error = state.decoder.finish().err().map(EventStreamError::Utf8);
                    state.terminate();
                    return Poll::Ready(error.map(Err));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::prelude::*;

    use futures::task::{waker_ref, ArcWake};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl ArcWake for Wakes {
        fn wake_by_ref(arc_self: &Arc<Self>) {
            arc_self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    type Chunk = Poll<Option<Result<&'static [u8], &'static str>>>;

    fn items<const N: usize>(
        chunks: [Chunk; N],
    ) -> impl Stream<Item = Result<&'static [u8], &'static str>> + Unpin {
        let mut chunks = IntoIterator::into_iter(chunks);
        futures::stream::poll_fn(move |_| chunks.next().unwrap_or(Poll::Ready(None)))
    }

    fn ready(bytes: &'static [u8]) -> Chunk {
        Poll::Ready(Some(Ok(bytes)))
    }

    fn event<B, E: core::fmt::Debug>(poll: Poll<Option<Result<B, E>>>) -> B {
        match poll {
            Poll::Ready(Some(Ok(value))) => value,
            other => panic!(
                "expected an SSE event, got {}",
                if other.is_pending() {
                    "Pending"
                } else {
                    "EOF or error"
                }
            ),
        }
    }

    #[tokio::test]
    async fn leading_bom_is_removed_once_at_all_split_points() {
        let bytes = "\u{feff}\u{feff}data:ignored\n\ndata:\u{feff}hello 👍\n\n".as_bytes();
        for split in 0..=bytes.len() {
            let events = EventStream::new(futures::stream::iter([
                Ok::<_, ()>(&bytes[..split]),
                Ok(&bytes[split..]),
            ]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, "\u{feff}hello 👍");
        }
        let events = EventStream::new(futures::stream::iter(bytes.chunks(1).map(Ok::<_, ()>)))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "\u{feff}hello 👍");

        let events = EventStream::new(items([ready(b"\xef\xbb\xbfdata:x\n\n")]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn one_complete_event_per_chunk_uses_no_decoded_scratch() {
        let frames = [
            b"data: {\"type\":\"response.created\"}\n\n".as_slice(),
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"👍\"}\n\n".as_bytes(),
            b"data: {\"type\":\"response.completed\"}\n\n",
        ];
        let mut stream = EventStream::new(futures::stream::iter(frames.map(Ok::<_, ()>)));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for frame in frames {
            let expected = core::str::from_utf8(&frame[6..frame.len() - 2]).unwrap();
            assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, expected);
            assert_eq!(stream.state.decoded.capacity(), 0);
            assert!(stream.state.input.is_none());
        }
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
    }

    #[test]
    fn malformed_utf8_is_reported_without_waiting_and_keeps_prior_events() {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        for chunks in [
            [
                ready(b"data:a\n\n\xff"),
                ready(b"data:x\n\n"),
                Poll::Pending,
            ],
            [
                ready(b"data:a\n\n\xe2"),
                ready(b"data:x\n\n"),
                Poll::Pending,
            ],
            [
                ready(b"data:a\n\n\xffdata:x\n\n"),
                Poll::Pending,
                Poll::Pending,
            ],
        ] {
            let mut stream = EventStream::new(items(chunks));
            assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "a");
            assert!(matches!(
                stream.poll_next_unpin(&mut cx),
                Poll::Ready(Some(Err(EventStreamError::Utf8(e))))
                    if e.utf8_error().error_len().is_some()
            ));
            assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        }

        let mut stream = EventStream::new(items([
            ready(b"data:x\n\n"),
            ready(b"\xe2"),
            Poll::Pending,
            Poll::Ready(None),
        ]));
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "x");
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert!(matches!(
            stream.poll_next_unpin(&mut cx),
            Poll::Ready(Some(Err(EventStreamError::Utf8(e))))
                if e.utf8_error().error_len().is_none()
        ));
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
    }

    #[tokio::test]
    async fn cr_lf_and_crlf_at_all_split_points() {
        let bytes = b"data:x\r\r\ndata:y\n\rdata:z\r\n\r\ndata:discarded\r";
        for split in 0..=bytes.len() {
            let events = EventStream::new(futures::stream::iter([
                Ok::<_, ()>(&bytes[..split]),
                Ok(&bytes[split..]),
            ]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
            assert_eq!(
                events.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(),
                ["x", "y", "z"]
            );
        }
        for end in [Poll::Pending, Poll::Ready(None)] {
            let mut stream = EventStream::new(items([ready(b"data:x\r\r"), end]));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "x");
            assert_eq!(stream.poll_next_unpin(&mut cx), end.map(|_| None));
        }
    }

    #[test]
    fn id_only_blocks_commit_and_unterminated_ids_do_not() {
        let mut stream = EventStream::new(items([
            ready(b"data:a\n\n"),
            ready(b"id:7\n"),
            Poll::Pending,
            ready(b"\nid:a\0b\n\ndata:b\n\n"),
            ready(b"id:\n\n"),
            Poll::Pending,
            ready(b"data:c\n\nid:uncommitted\n"),
            Poll::Ready(None),
        ]));
        stream.set_last_event_id("seed");
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).id, "seed");
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.last_event_id(), "seed");
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).id, "7");
        assert_eq!(stream.last_event_id(), "7");
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.last_event_id(), "");
        stream.set_last_event_id("midstream");
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).id, "midstream");
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        assert_eq!(stream.last_event_id(), "midstream");
    }

    #[test]
    fn data_less_blocks_keep_one_committed_id() {
        let id = "i".repeat(8192);
        let input = "\n".repeat(4096).into_bytes();
        let mut stream = EventStream::new(futures::stream::iter([Ok::<_, ()>(input)]));
        stream.set_last_event_id(id.clone());
        let addr = stream.last_event_id().as_ptr();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        assert_eq!(stream.last_event_id(), id);
        assert_eq!(stream.last_event_id().as_ptr(), addr);
        assert_eq!(stream.state.parser.scanned_bytes, 4096);
    }

    #[test]
    fn retry_control_persists_without_changing_per_event_metadata() {
        let mut stream = EventStream::new(items([
            ready(b"retry:50"),
            ready(b"00\n\n"),
            Poll::Pending,
            ready(b"data:x\n\ndata:y\nretry:00042\nretry:+1\nretry:18446744073709551616\nretry:  1\nretry:\n\n"),
            ready(b"retry:0\r"),
            Poll::Pending,
            ready(b"\nretry:5"),
            Poll::Ready(None),
        ]));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.retry_delay(), Some(Duration::from_millis(5000)));
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).retry, None);
        assert_eq!(
            event(stream.poll_next_unpin(&mut cx)).retry,
            Some(Duration::from_millis(42))
        );
        assert_eq!(stream.retry_delay(), Some(Duration::from_millis(42)));
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.retry_delay(), Some(Duration::ZERO));
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        assert_eq!(stream.retry_delay(), Some(Duration::ZERO));
    }

    #[test]
    fn source_errors_preserve_partial_input_for_resumable_transports() {
        let mut stream = EventStream::new(items([
            ready(b"data: \xf0\x9f"),
            Poll::Ready(Some(Err("transient"))),
            ready(b"\x91\x8d\n\n"),
        ]));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert_eq!(
            stream.poll_next_unpin(&mut cx),
            Poll::Ready(Some(Err(EventStreamError::Transport("transient"))))
        );
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "👍");
    }

    #[test]
    fn yields_after_bounded_source_polls_and_wakes_for_continuation() {
        let wakes = Arc::new(Wakes::default());
        let waker = waker_ref(&wakes);
        let mut cx = Context::from_waker(&waker);
        for bytes in [b"".as_slice(), b":comment\n", b"x"] {
            let mut polls = 0;
            {
                let source = futures::stream::poll_fn(|_| {
                    polls += 1;
                    if polls <= POLL_CHUNKS + 2 {
                        return Poll::Ready(Some(Ok::<_, ()>(bytes)));
                    }
                    Poll::Pending
                });
                let mut stream = EventStream::new(source);
                let before = wakes.0.load(Ordering::Relaxed);
                assert!(stream.poll_next_unpin(&mut cx).is_pending());
                assert_eq!(wakes.0.load(Ordering::Relaxed), before + 1);
            }
            assert_eq!(polls, POLL_CHUNKS);
        }
    }

    #[test]
    fn large_chunk_and_fragmented_line_have_linear_scan_work() {
        let wakes = Arc::new(Wakes::default());
        let waker = waker_ref(&wakes);
        let mut cx = Context::from_waker(&waker);
        let mut bytes = b":\n".repeat(POLL_BYTES);
        bytes.extend_from_slice(b"data:ok\n\n");
        let mut stream = EventStream::new(futures::stream::iter([Ok::<_, ()>(bytes.as_slice())]));
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.state.input_pos, POLL_BYTES);
        assert_eq!(stream.state.parser.scanned_bytes, POLL_BYTES);
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(stream.state.input_pos, 2 * POLL_BYTES);
        assert_eq!(stream.state.parser.scanned_bytes, 2 * POLL_BYTES);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "ok");
        assert_eq!(stream.state.parser.scanned_bytes, bytes.len());

        let fragments = b"x".repeat(8 * POLL_CHUNKS);
        let suffix = b"\ndata:ok\n\n";
        let chunks = fragments.chunks(1).chain(suffix.chunks(1)).map(Ok::<_, ()>);
        let mut stream = EventStream::new(futures::stream::iter(chunks));
        for i in 1..=8 {
            assert!(stream.poll_next_unpin(&mut cx).is_pending());
            assert_eq!(stream.state.parser.scanned_bytes, i * POLL_CHUNKS);
        }
        assert_eq!(event(stream.poll_next_unpin(&mut cx)).data, "ok");
        assert_eq!(
            stream.state.parser.scanned_bytes,
            fragments.len() + suffix.len()
        );
    }

    #[test]
    fn fields_and_scalars_resume_across_byte_budgets() {
        let mut bytes = b"data:".to_vec();
        bytes.extend_from_slice(&b"x".repeat(POLL_BYTES - bytes.len() - 2));
        bytes.extend_from_slice("👍\r\n\r\n".as_bytes());
        let mut stream = EventStream::new(futures::stream::iter([Ok::<_, ()>(bytes)]));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        let event = event(stream.poll_next_unpin(&mut cx));
        assert!(event.data.ends_with("👍"));
        assert_eq!(event.data.len(), POLL_BYTES - 5 - 2 + 4);
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
        assert_eq!(stream.state.decoded.capacity(), 0);
    }

    #[tokio::test]
    async fn valid_data_fields() {
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: Hello, world!\n\n"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![Event {
                event: "message".to_string(),
                data: "Hello, world!".to_string(),
                ..Default::default()
            }]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![
                Ok::<_, ()>("data: Hello,"),
                Ok::<_, ()>(" world!\n\n")
            ]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![Event {
                event: "message".to_string(),
                data: "Hello, world!".to_string(),
                ..Default::default()
            }]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![
                Ok::<_, ()>("data: Hello,"),
                Ok::<_, ()>(""),
                Ok::<_, ()>(" world!\n\n")
            ]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![Event {
                event: "message".to_string(),
                data: "Hello, world!".to_string(),
                ..Default::default()
            }]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: Hello, world!\n"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: Hello,\ndata: world!\n\n"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![Event {
                event: "message".to_string(),
                data: "Hello,\nworld!".to_string(),
                ..Default::default()
            }]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: Hello,\n\ndata: world!\n\n"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "message".to_string(),
                    data: "Hello,".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "world!".to_string(),
                    ..Default::default()
                }
            ]
        );
    }

    #[tokio::test]
    async fn spec_examples() {
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: This is the first message.

data: This is the second message, it
data: has two lines.

data: This is the third message.

"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "message".to_string(),
                    data: "This is the first message.".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "This is the second message, it\nhas two lines.".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "This is the third message.".to_string(),
                    ..Default::default()
                }
            ]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "event: add
data: 73857293

event: remove
data: 2153

event: add
data: 113411

"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "add".to_string(),
                    data: "73857293".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "remove".to_string(),
                    data: "2153".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "add".to_string(),
                    data: "113411".to_string(),
                    ..Default::default()
                }
            ]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data: YHOO
data: +2
data: 10

"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![Event {
                event: "message".to_string(),
                data: "YHOO\n+2\n10".to_string(),
                ..Default::default()
            },]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                ": test stream

data: first event
id: 1

data:second event
id

data:  third event

"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "message".to_string(),
                    id: "1".to_string(),
                    data: "first event".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "second event".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: " third event".to_string(),
                    ..Default::default()
                }
            ]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data

data
data

data:
"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "message".to_string(),
                    data: "".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "\n".to_string(),
                    ..Default::default()
                },
            ]
        );
        assert_eq!(
            EventStream::new(futures::stream::iter(vec![Ok::<_, ()>(
                "data:test

data: test

"
            )]))
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
            vec![
                Event {
                    event: "message".to_string(),
                    data: "test".to_string(),
                    ..Default::default()
                },
                Event {
                    event: "message".to_string(),
                    data: "test".to_string(),
                    ..Default::default()
                },
            ]
        );
    }
}

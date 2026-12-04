//! Runtime regression coverage for body adapters and buffering extractors.

use axum_core::{
    body::Body,
    extract::{
        rejection::{BytesRejection, FailedToBufferBody, StringRejection},
        DefaultBodyLimit, FromRequest, Request,
    },
    response::IntoResponse,
    BoxError, Error,
};
use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use http::{HeaderMap, StatusCode};
use http_body::{Body as HttpBody, Frame, SizeHint};
use http_body_util::{BodyExt, Full, Limited};
use std::{
    error::Error as StdError,
    fmt,
    future::{poll_fn, Future},
    pin::{pin, Pin},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Wake, Waker},
};

#[derive(Default)]
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

// The fixture bodies are immediately ready; the only pending polls must self-wake.
fn run<T>(future: impl Future<Output = T>) -> T {
    let mut future = pin!(future);
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    for _ in 0..128 {
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => assert_ne!(wakes.0.swap(0, Ordering::Relaxed), 0),
        }
    }
    panic!("finite fixture failed to complete");
}

type BodyFrame = Result<Frame<Bytes>, BoxError>;

struct Frames {
    frames: std::vec::IntoIter<BodyFrame>,
    bytes: u64,
}

impl HttpBody for Frames {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<BodyFrame>> {
        let frame = self.frames.next();
        if let Some(Ok(frame)) = &frame {
            if let Some(data) = frame.data_ref() {
                self.bytes -= data.len() as u64;
            }
        }
        Poll::Ready(frame)
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.bytes)
    }
}

fn body(frames: impl IntoIterator<Item = BodyFrame>) -> Body {
    let frames: Vec<_> = frames.into_iter().collect();
    let bytes = frames
        .iter()
        .filter_map(|frame| frame.as_ref().ok()?.data_ref())
        .map(|data| data.len() as u64)
        .sum();
    Body::new(Frames {
        frames: frames.into_iter(),
        bytes,
    })
}

fn data(bytes: &'static [u8]) -> BodyFrame {
    Ok(Frame::data(Bytes::from_static(bytes)))
}

fn trailers() -> BodyFrame {
    Ok(Frame::trailers(HeaderMap::new()))
}

#[test]
fn stream_item_hints_are_not_body_byte_hints() {
    let size = 1 << 20;
    let mut stream = Body::from(vec![0; size]).into_data_stream();
    assert_eq!(HttpBody::size_hint(&stream).exact(), Some(size as u64));

    let (lower, upper) = Stream::size_hint(&stream);
    let mut collected = Vec::with_capacity(lower);
    assert_eq!(collected.capacity(), 0);
    while let Some(item) = run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))) {
        collected.push(item.unwrap());
    }
    assert_eq!(collected.len(), 1);
    assert_eq!(collected[0].len(), size);
    assert!(lower <= collected.len());
    assert!(upper.map_or(true, |upper| collected.len() <= upper));

    for (frame, count) in [
        (data(b""), 1),
        (trailers(), 0),
        (Err("read failed".into()), 1),
    ] {
        let mut stream = body([frame]).into_data_stream();
        assert_eq!(HttpBody::size_hint(&stream).exact(), Some(0));
        let (lower, upper) = Stream::size_hint(&stream);
        let mut seen = 0;
        while run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))).is_some() {
            seen += 1;
        }
        assert_eq!(seen, count);
        assert!(lower <= seen);
        assert!(upper.map_or(true, |upper| seen <= upper));
    }

    let mut stream = body([trailers()]).into_data_stream();
    assert!(run(stream.frame()).unwrap().unwrap().is_trailers());
}

struct StreamFn<F>(F);

impl<T, F: FnMut() -> Option<T> + Unpin> Stream for StreamFn<F> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<T>> {
        Poll::Ready((self.0)())
    }
}

#[test]
fn from_stream_preserves_error_cause_and_continues_after_error() {
    let mut polls = 0;
    let mut body = Body::from_stream(StreamFn(move || {
        polls += 1;
        match polls {
            1 => Some(Err(std::io::Error::other("fixture read failed"))),
            2 => Some(Ok(Bytes::from_static(b"still open"))),
            3 => None,
            _ => panic!("source polled after EOF"),
        }
    }));

    let error = run(body.frame()).unwrap().unwrap_err();
    let source = error.source().unwrap();
    assert!(source.is::<std::io::Error>());
    assert!(source.source().is_none());
    assert_eq!(
        run(body.frame()).unwrap().unwrap().into_data().unwrap(),
        b"still open"[..]
    );
    assert!(run(body.frame()).is_none());
}

#[test]
fn from_stream_does_not_repoll_source_after_eof() {
    let mut ended = false;
    let mut body = Body::from_stream(StreamFn(move || {
        assert!(!ended, "source polled after EOF");
        ended = true;
        None::<Result<Bytes, std::io::Error>>
    }));
    assert!(run(body.frame()).is_none());
    assert!(run(body.frame()).is_none());
}

fn length_error() -> BoxError {
    run(Limited::new(Full::new(Bytes::from_static(b"x")), 0).collect()).unwrap_err()
}

fn wrapped(mut cause: BoxError, depth: usize) -> BoxError {
    for _ in 0..depth {
        cause = Box::new(Error::new(cause));
    }
    cause
}

#[test]
fn length_rejection_does_not_depend_on_axum_wrapper_depth() {
    for depth in [0, 1, 2, 3, 16] {
        let mut error = Some(wrapped(length_error(), depth));
        let stream = StreamFn(move || error.take().map(Err::<Bytes, _>));
        let req = Request::new(Body::from_stream(stream));
        let rejection = run(Bytes::from_request(req, &())).unwrap_err();
        assert!(matches!(
            &rejection,
            BytesRejection::FailedToBufferBody(FailedToBufferBody::LengthLimitError(_))
        ));
        assert_eq!(
            rejection.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}

#[derive(Debug)]
struct ContextError(BoxError);

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fixture read failed")
    }
}

impl StdError for ContextError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.0)
    }
}

#[test]
fn non_axum_wrapper_keeps_unknown_error_policy_and_details() {
    let mut error = Some(wrapped(Box::new(ContextError(length_error())), 8));
    let stream = StreamFn(move || error.take().map(Err::<Bytes, _>));
    let rejection = run(Bytes::from_request(
        Request::new(Body::from_stream(stream)),
        &(),
    ))
    .unwrap_err();
    assert!(matches!(
        &rejection,
        BytesRejection::FailedToBufferBody(FailedToBufferBody::UnknownBodyError(_))
    ));
    assert!(rejection
        .source()
        .unwrap()
        .source()
        .unwrap()
        .is::<ContextError>());
    let response = rejection.into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = run(response.into_body().collect()).unwrap().to_bytes();
    assert_eq!(
        text,
        b"Failed to buffer the request body: fixture read failed"[..]
    );
}

fn request(frames: impl IntoIterator<Item = BodyFrame>, limit: usize) -> Request {
    let mut req = Request::new(body(frames));
    DefaultBodyLimit::max(limit).apply(&mut req);
    req
}

#[test]
fn buffering_extractors_drain_to_eof_and_keep_body_limit() {
    for (frames, want) in [
        ([data(b"a"), data(b"b"), trailers()], &b"ab"[..]),
        ([data(b"a"), trailers(), data(b"b")], &b"ab"[..]),
        ([data(b""), trailers(), data(b"")], &b""[..]),
    ] {
        assert_eq!(
            run(Bytes::from_request(request(frames, 2), &())).unwrap(),
            want
        );
    }

    assert_eq!(
        run(BytesMut::from_request(
            request([data(b"a"), data(b"b"), trailers()], 2),
            &()
        ))
        .unwrap(),
        &b"ab"[..]
    );
    assert_eq!(
        run(BytesMut::from_request(
            request([data(b"a"), trailers(), data(b"b")], 2),
            &()
        ))
        .unwrap(),
        &b"ab"[..]
    );
    assert!(run(BytesMut::from_request(request([], 0), &()))
        .unwrap()
        .is_empty());

    for limit in [1, 2] {
        let frames = || {
            [
                data(b"a"),
                trailers(),
                data(b"b"),
                Err("read failed".into()),
            ]
        };
        let req = || request(frames(), limit);
        let bytes = run(Bytes::from_request(req(), &())).unwrap_err();
        let bytes_mut = run(BytesMut::from_request(req(), &())).unwrap_err();
        let want = if limit == 1 {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        assert_eq!(bytes.into_response().status(), want);
        assert_eq!(bytes_mut.into_response().status(), want);
    }
}

fn assert_yields<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);
    assert!(future.as_mut().poll(&mut cx).is_pending());
    assert_ne!(wakes.0.load(Ordering::Relaxed), 0);
    run(future)
}

#[test]
fn always_ready_frame_adapters_yield_and_preserve_data() {
    let mut stream = body((0..1024).map(|_| trailers()).chain([data(b"x")])).into_data_stream();
    let item = assert_yields(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)));
    assert_eq!(item.unwrap().unwrap(), b"x"[..]);
    assert!(run(poll_fn(|cx| Pin::new(&mut stream).poll_next(cx))).is_none());

    let req = || request((0..1024).map(|_| data(b"")).chain([data(b"x")]), 1);
    assert_eq!(
        assert_yields(Bytes::from_request(req(), &())).unwrap(),
        b"x"[..]
    );
    assert_eq!(
        assert_yields(BytesMut::from_request(req(), &())).unwrap(),
        b"x"[..]
    );
    assert_eq!(
        assert_yields(String::from_request(req(), &())).unwrap(),
        "x"
    );
}

struct PauseAfterFirst(u8);

impl Stream for PauseAfterFirst {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0 += 1;
        match self.0 {
            1 => Poll::Ready(Some(Ok(Bytes::from_static(b"left")))),
            2 => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            3 => Poll::Ready(Some(Ok(Bytes::from_static(b"right")))),
            _ => Poll::Ready(None),
        }
    }
}

#[test]
fn buffering_resumes_after_source_pending_and_retains_single_bytes_chunk() {
    let req = || Request::new(Body::from_stream(PauseAfterFirst(0)));
    assert_eq!(
        assert_yields(Bytes::from_request(req(), &())).unwrap(),
        b"leftright"[..]
    );
    assert_eq!(
        assert_yields(BytesMut::from_request(req(), &())).unwrap(),
        b"leftright"[..]
    );

    let single = Bytes::from(vec![0; 128]);
    let ptr = single.as_ptr();
    let bytes = run(Bytes::from_request(Request::new(Body::from(single)), &())).unwrap();
    assert_eq!(bytes.as_ptr(), ptr);
}

#[test]
fn raw_request_bypasses_extractor_limit_and_string_checks_utf8() {
    let req = request([data(b"raw")], 0);
    let raw = run(Request::from_request(req, &())).unwrap().into_body();
    assert_eq!(run(raw.collect()).unwrap().to_bytes(), b"raw"[..]);

    let err = run(String::from_request(request([data(b"\xff")], 1), &())).unwrap_err();
    assert!(matches!(err, StringRejection::InvalidUtf8(_)));
    assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
}

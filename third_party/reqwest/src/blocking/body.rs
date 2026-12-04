use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek};
use std::mem::{self, MaybeUninit};
use std::ptr;

use bytes::Bytes;
use futures_channel::mpsc;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::async_impl;

/// The body of a `Request`.
///
/// In most cases, this is not needed directly, as the
/// [`RequestBuilder.body`][builder] method uses `Into<Body>`, which allows
/// passing many things (like a string or vector of bytes).
///
/// [builder]: ./struct.RequestBuilder.html#method.body
#[derive(Debug)]
pub struct Body {
    kind: Kind,
}

impl Body {
    /// Instantiate a `Body` from a reader.
    ///
    /// # Note
    ///
    /// While allowing for many types to be used, these bodies do not have
    /// a way to reset to the beginning and be reused. This means that when
    /// encountering a 307 or 308 status code, instead of repeating the
    /// request at the new location, the `Response` will be returned with
    /// the redirect status code set.
    ///
    /// ```rust
    /// # use std::fs::File;
    /// # use reqwest::blocking::Body;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let file = File::open("national_secrets.txt")?;
    /// let body = Body::new(file);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Reader calls run on a blocking worker. A timed-out request stops waiting,
    /// but cannot interrupt a reader call already in progress.
    ///
    /// If you have a set of bytes, like `String` or `Vec<u8>`, using the
    /// `From` implementations for `Body` will store the data in a manner
    /// it can be reused.
    ///
    /// ```rust
    /// # use reqwest::blocking::Body;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let s = "A stringy body";
    /// let body = Body::from(s);
    /// # Ok(())
    /// # }
    /// ```
    pub fn new<R: Read + Send + 'static>(reader: R) -> Body {
        Body {
            kind: Kind::Reader(ReaderBody {
                reader: Box::new(reader),
                len: None,
                prefix: Vec::new(),
            }),
        }
    }

    /// Create a `Body` from a `Read` where the size is known in advance
    /// but the data should not be fully loaded into memory. This will
    /// set the `Content-Length` header and stream from the `Read`.
    /// Only the declared number of bytes are read. Ending earlier is an error.
    ///
    /// ```rust
    /// # use std::fs::File;
    /// # use reqwest::blocking::Body;
    /// # fn run() -> Result<(), Box<dyn std::error::Error>> {
    /// let file = File::open("a_large_file.txt")?;
    /// let file_size = file.metadata()?.len();
    /// let body = Body::sized(file, file_size);
    /// # Ok(())
    /// # }
    /// ```
    pub fn sized<R: Read + Send + 'static>(reader: R, len: u64) -> Body {
        Body {
            kind: Kind::Reader(ReaderBody {
                reader: Box::new(ExactSizeReader {
                    reader,
                    remaining: len,
                }),
                len: Some(len),
                prefix: Vec::new(),
            }),
        }
    }

    /// Returns the body as a byte slice if the body is already buffered in
    /// memory. For streamed requests this method returns `None`.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self.kind {
            Kind::Reader(_) => None,
            Kind::Bytes(ref bytes) => Some(bytes.as_ref()),
        }
    }

    /// Converts streamed requests to their buffered equivalent and
    /// returns a reference to the buffer. If the request is already
    /// buffered, this has no effect. If reading fails, bytes already read are
    /// retained for retrying or sending this body.
    ///
    /// Be aware that for large requests this method is expensive
    /// and may cause your program to run out of memory.
    pub fn buffer(&mut self) -> Result<&[u8], crate::Error> {
        match self.kind {
            Kind::Reader(ref mut body) => {
                io::copy(&mut body.reader, &mut body.prefix).map_err(crate::error::builder)?;
                self.kind = Kind::Bytes(mem::take(&mut body.prefix).into());
                self.buffer()
            }
            Kind::Bytes(ref bytes) => Ok(bytes.as_ref()),
        }
    }

    #[cfg(feature = "multipart")]
    pub(crate) fn len(&self) -> Option<u64> {
        match self.kind {
            Kind::Reader(ref body) => body.len,
            Kind::Bytes(ref bytes) => Some(bytes.len() as u64),
        }
    }

    #[cfg(feature = "multipart")]
    pub(crate) fn into_reader(self) -> Reader {
        match self.kind {
            Kind::Reader(body) => Reader::Reader(body.into_reader()),
            Kind::Bytes(b) => Reader::Bytes(Cursor::new(b)),
        }
    }

    pub(crate) fn into_async(self) -> (Option<Sender>, async_impl::Body, Option<u64>) {
        match self.kind {
            Kind::Reader(body) => {
                let len = body.len;
                let (tx, rx) = mpsc::channel(0);
                let tx = Sender {
                    body: (body.into_reader(), len),
                    tx,
                };
                (Some(tx), async_impl::Body::stream(rx), len)
            }
            Kind::Bytes(chunk) => {
                let len = chunk.len() as u64;
                (None, async_impl::Body::reusable(chunk), Some(len))
            }
        }
    }

    pub(crate) fn try_clone(&self) -> Option<Body> {
        self.kind.try_clone().map(|kind| Body { kind })
    }
}

enum Kind {
    Reader(ReaderBody),
    Bytes(Bytes),
}

struct ReaderBody {
    reader: Box<dyn Read + Send>,
    len: Option<u64>,
    prefix: Vec<u8>,
}

impl ReaderBody {
    fn into_reader(self) -> Box<dyn Read + Send> {
        if self.prefix.is_empty() {
            self.reader
        } else {
            Box::new(Cursor::new(self.prefix).chain(self.reader))
        }
    }
}

struct ExactSizeReader<R> {
    reader: R,
    remaining: u64,
}

impl<R: Read> Read for ExactSizeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.remaining.min(buf.len() as u64) as usize;
        if len == 0 {
            return Ok(0);
        }
        match self.reader.read(&mut buf[..len])? {
            0 => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "request body ended before its declared length",
            )),
            n => {
                self.remaining -= n as u64;
                Ok(n)
            }
        }
    }
}

impl Kind {
    fn try_clone(&self) -> Option<Kind> {
        match self {
            Kind::Reader(..) => None,
            Kind::Bytes(v) => Some(Kind::Bytes(v.clone())),
        }
    }
}

impl From<Vec<u8>> for Body {
    #[inline]
    fn from(v: Vec<u8>) -> Body {
        Body {
            kind: Kind::Bytes(v.into()),
        }
    }
}

impl From<String> for Body {
    #[inline]
    fn from(s: String) -> Body {
        s.into_bytes().into()
    }
}

impl From<&'static [u8]> for Body {
    #[inline]
    fn from(s: &'static [u8]) -> Body {
        Body {
            kind: Kind::Bytes(Bytes::from_static(s)),
        }
    }
}

impl From<&'static str> for Body {
    #[inline]
    fn from(s: &'static str) -> Body {
        s.as_bytes().into()
    }
}

impl From<File> for Body {
    /// Streams from the file's current position. Length is inferred only from
    /// a seekable regular file with nonzero metadata length.
    #[inline]
    fn from(mut f: File) -> Body {
        if let Ok(metadata) = f.metadata() {
            if metadata.is_file() && metadata.len() != 0 {
                if let Ok(position) = f.stream_position() {
                    return Body::sized(f, metadata.len().saturating_sub(position));
                }
            }
        }
        Body::new(f)
    }
}
impl From<Bytes> for Body {
    #[inline]
    fn from(b: Bytes) -> Body {
        Body {
            kind: Kind::Bytes(b),
        }
    }
}

impl fmt::Debug for Kind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Kind::Reader(ref body) => f
                .debug_struct("Reader")
                .field("length", &DebugLength(&body.len))
                .finish(),
            Kind::Bytes(ref v) => fmt::Debug::fmt(v, f),
        }
    }
}

struct DebugLength<'a>(&'a Option<u64>);

impl<'a> fmt::Debug for DebugLength<'a> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self.0 {
            Some(ref len) => fmt::Debug::fmt(len, f),
            None => f.write_str("Unknown"),
        }
    }
}

#[cfg(feature = "multipart")]
pub(crate) enum Reader {
    Reader(Box<dyn Read + Send>),
    Bytes(Cursor<Bytes>),
}

#[cfg(feature = "multipart")]
impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match *self {
            Reader::Reader(ref mut rdr) => rdr.read(buf),
            Reader::Bytes(ref mut rdr) => rdr.read(buf),
        }
    }
}

pub(crate) struct Sender {
    body: (Box<dyn Read + Send>, Option<u64>),
    tx: mpsc::Sender<Result<Bytes, Abort>>,
}

pub(crate) enum UploadError {
    Closed,
    Read(crate::Error),
}

#[derive(Debug)]
struct Abort;

impl fmt::Display for Abort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("abort request body")
    }
}

impl std::error::Error for Abort {}

async fn send_future(
    sender: Sender,
    mut canceled: oneshot::Receiver<()>,
) -> Result<(), UploadError> {
    use bytes::{BufMut, BytesMut};
    use futures_util::future::{select, Either};
    use futures_util::SinkExt;
    use std::cmp;

    let (mut body, len) = sender.body;
    if len == Some(0) {
        return Ok(());
    }
    let cap = cmp::min(len.unwrap_or(8192), 8192);
    let mut buf = BytesMut::zeroed(cap as usize);
    buf.clear();
    let mut tx = sender.tx;

    loop {
        if !matches!(
            canceled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ) || tx.is_closed()
        {
            return Err(UploadError::Closed);
        }

        if buf.capacity() == 0 {
            buf.reserve(8192);
            // Read can inspect the entire slice, so initialize new capacity.
            let uninit = buf.spare_capacity_mut();
            unsafe {
                ptr::write_bytes(uninit.as_mut_ptr().cast::<u8>(), 0, uninit.len());
            }
        }

        let bytes = unsafe {
            mem::transmute::<&mut [MaybeUninit<u8>], &mut [u8]>(buf.spare_capacity_mut())
        };
        match body.read(bytes) {
            Ok(0) => return Ok(()),
            Ok(n) => unsafe {
                buf.advance_mut(n);
            },
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = tx.clone().try_send(Err(Abort));
                return Err(UploadError::Read(crate::error::body(e)));
            }
        }

        // Wait for backpressure or cancellation without letting the worker
        // read ahead. Cancellation cannot preempt a Read already in progress.
        let send = tx.send(Ok(buf.split().freeze()));
        match select(&mut canceled, send).await {
            Either::Right((Ok(()), _)) => (),
            _ => return Err(UploadError::Closed),
        }
    }
}

impl Sender {
    pub(crate) async fn send(self, runtime: &Handle) -> Result<(), UploadError> {
        let (cancel, canceled) = oneshot::channel();
        let handle = runtime.clone();
        let result = runtime
            .spawn_blocking(move || handle.block_on(send_future(self, canceled)))
            .await;
        // Dropping the wait future drops this sender even while a Read is pending.
        drop(cancel);
        match result {
            Ok(result) => result,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => Err(UploadError::Closed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{SeekFrom, Write};

    struct FailsAfterPrefix(u8);

    impl Read for FailsAfterPrefix {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let step = self.0;
            self.0 += 1;
            match step {
                0 => (&b"ab"[..]).read(buf),
                1 => Err(io::ErrorKind::Other.into()),
                2 => (&b"cd"[..]).read(buf),
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn audited_blocking_retains_failed_buffer_prefix() {
        let mut body = Body::sized(FailsAfterPrefix(0), 4);
        assert!(body.buffer().is_err());
        assert_eq!(body.buffer().unwrap(), b"abcd");

        let mut body = Body::sized(FailsAfterPrefix(0), 4);
        assert!(body.buffer().is_err());
        let Kind::Reader(body) = body.kind else {
            unreachable!();
        };
        let mut bytes = Vec::new();
        body.into_reader().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"abcd");
    }

    #[test]
    fn audited_blocking_enforces_sized_reader_limit() {
        let mut longer = Cursor::new([0; 16384]);
        let mut reader = ExactSizeReader {
            reader: &mut longer,
            remaining: 9000,
        };
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!((longer.position(), bytes.len()), (9000, 9000));

        let mut short = Body::sized(&b"abc"[..], 4);
        let err = short.buffer().unwrap_err();
        assert!(format!("{err:?}").contains("before its declared length"));
    }

    #[test]
    fn audited_blocking_infers_file_length_from_its_cursor() {
        let path =
            std::env::temp_dir().join(format!("reqwest-body-audit-{}.tmp", std::process::id()));
        let mut file = File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        struct RemoveFile(std::path::PathBuf);
        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _remove = RemoveFile(path);
        assert_eq!(Body::from(file.try_clone().unwrap()).into_async().2, None);
        file.write_all(b"abcdef").unwrap();
        file.seek(SeekFrom::Start(2)).unwrap();
        assert_eq!(
            Body::from(file.try_clone().unwrap()).into_async().2,
            Some(4)
        );
        assert_eq!(Body::from(file).buffer().unwrap(), b"cdef");
    }
}

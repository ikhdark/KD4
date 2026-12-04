use crate::error::Error;
use crate::net::Socket;
use bytes::BytesMut;
use std::ops::ControlFlow;
use std::{cmp, io};

use crate::io::{AsyncRead, AsyncReadExt, ProtocolDecode, ProtocolEncode};

// Tokio, async-std, and std all use this as the default capacity for their buffered I/O.
const DEFAULT_BUF_SIZE: usize = 8192;

pub struct BufferedSocket<S> {
    socket: S,
    write_buf: WriteBuffer,
    read_buf: ReadBuffer,
}

pub struct WriteBuffer {
    buf: Vec<u8>,
    bytes_written: usize,
    bytes_flushed: usize,
}

pub struct ReadBuffer {
    read: BytesMut,
    available: BytesMut,
    oversized: bool,
}

impl<S: Socket> BufferedSocket<S> {
    pub fn new(socket: S) -> Self
    where
        S: Sized,
    {
        BufferedSocket {
            socket,
            write_buf: WriteBuffer {
                buf: Vec::with_capacity(DEFAULT_BUF_SIZE),
                bytes_written: 0,
                bytes_flushed: 0,
            },
            read_buf: ReadBuffer {
                read: BytesMut::new(),
                available: BytesMut::with_capacity(DEFAULT_BUF_SIZE),
                oversized: false,
            },
        }
    }

    pub async fn read_buffered(&mut self, len: usize) -> Result<BytesMut, Error> {
        self.try_read(|buf| {
            Ok(if buf.len() < len {
                ControlFlow::Continue(len)
            } else {
                ControlFlow::Break(buf.split_to(len))
            })
        })
        .await
    }

    /// Retryable read operation.
    ///
    /// The callback should check the contents of the buffer passed to it and either:
    ///
    /// * Remove a full message from the buffer and return [`ControlFlow::Break`], or:
    /// * Return [`ControlFlow::Continue`] with the expected _total_ length of the buffer,
    ///   _without_ modifying it.
    ///
    /// Cancel-safe as long as the callback does not modify the passed `BytesMut`
    /// before returning [`ControlFlow::Continue`].
    pub async fn try_read<F, R>(&mut self, mut try_read: F) -> Result<R, Error>
    where
        F: FnMut(&mut BytesMut) -> Result<ControlFlow<R, usize>, Error>,
    {
        loop {
            let read_len = match try_read(&mut self.read_buf.read)? {
                ControlFlow::Continue(read_len) => read_len,
                ControlFlow::Break(ret) => return Ok(ret),
            };

            self.read_buf.read(read_len, &mut self.socket).await?;
        }
    }

    pub fn write_buffer(&self) -> &WriteBuffer {
        &self.write_buf
    }

    pub fn write_buffer_mut(&mut self) -> &mut WriteBuffer {
        &mut self.write_buf
    }

    pub async fn read<'de, T>(&mut self, byte_len: usize) -> Result<T, Error>
    where
        T: ProtocolDecode<'de, ()>,
    {
        self.read_with(byte_len, ()).await
    }

    pub async fn read_with<'de, T, C>(&mut self, byte_len: usize, context: C) -> Result<T, Error>
    where
        T: ProtocolDecode<'de, C>,
    {
        T::decode_with(self.read_buffered(byte_len).await?.freeze(), context)
    }

    #[inline(always)]
    pub fn write<'en, T>(&mut self, value: T) -> Result<(), Error>
    where
        T: ProtocolEncode<'en, ()>,
    {
        self.write_with(value, ())
    }

    #[inline(always)]
    pub fn write_with<'en, T, C>(&mut self, value: T, context: C) -> Result<(), Error>
    where
        T: ProtocolEncode<'en, C>,
    {
        value.encode_with(self.write_buf.buf_mut(), context)?;
        self.write_buf.bytes_written = self.write_buf.buf.len();
        self.write_buf.sanity_check();

        Ok(())
    }

    pub async fn flush(&mut self) -> io::Result<()> {
        while !self.write_buf.is_empty() {
            let written = self.socket.write(self.write_buf.get()).await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.write_buf.consume(written);
            self.write_buf.sanity_check();
        }

        self.socket.flush().await?;

        Ok(())
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.flush().await?;
        self.socket.shutdown().await
    }

    pub fn shrink_buffers(&mut self) {
        // Won't drop data still in the buffer.
        self.write_buf.shrink();
        self.read_buf.shrink();
    }

    pub fn into_inner(self) -> S {
        self.socket
    }

    pub fn boxed(self) -> BufferedSocket<Box<dyn Socket>> {
        BufferedSocket {
            socket: Box::new(self.socket),
            write_buf: self.write_buf,
            read_buf: self.read_buf,
        }
    }
}

impl WriteBuffer {
    fn sanity_check(&self) {
        assert_ne!(self.buf.capacity(), 0);
        assert!(self.bytes_written <= self.buf.len());
        assert!(self.bytes_flushed <= self.bytes_written);
    }

    pub fn buf_mut(&mut self) -> &mut Vec<u8> {
        self.buf.truncate(self.bytes_written);
        self.sanity_check();
        &mut self.buf
    }

    pub fn init_remaining_mut(&mut self) -> &mut [u8] {
        self.buf.resize(self.buf.capacity(), 0);
        self.sanity_check();
        &mut self.buf[self.bytes_written..]
    }

    pub fn put_slice(&mut self, slice: &[u8]) {
        // If we already have an initialized area that can fit the slice,
        // don't change `self.buf.len()`
        if let Some(dest) = self.buf[self.bytes_written..].get_mut(..slice.len()) {
            dest.copy_from_slice(slice);
        } else {
            self.buf.truncate(self.bytes_written);
            self.buf.extend_from_slice(slice);
        }
        self.advance(slice.len());
        self.sanity_check();
    }

    pub fn advance(&mut self, amt: usize) {
        let new_bytes_written = self
            .bytes_written
            .checked_add(amt)
            .expect("self.bytes_written + amt overflowed");

        assert!(new_bytes_written <= self.buf.len());

        self.bytes_written = new_bytes_written;

        self.sanity_check();
    }

    /// Read into the buffer from `source`, returning the number of bytes read.
    ///
    /// The buffer is automatically advanced by the number of bytes read.
    pub async fn read_from(&mut self, mut source: impl AsyncRead + Unpin) -> io::Result<usize> {
        let read = match () {
            // Tokio lets us read into the buffer without zeroing first
            #[cfg(feature = "_rt-tokio")]
            _ => source.read_buf(self.buf_mut()).await?,
            #[cfg(not(feature = "_rt-tokio"))]
            _ => source.read(self.init_remaining_mut()).await?,
        };

        if read > 0 {
            self.advance(read);
        }

        Ok(read)
    }

    pub fn is_empty(&self) -> bool {
        self.bytes_flushed >= self.bytes_written
    }

    /// Returns whether the buffer has no spare capacity at the write cursor.
    pub fn is_full(&self) -> bool {
        self.bytes_written == self.buf.capacity()
    }

    pub fn get(&self) -> &[u8] {
        &self.buf[self.bytes_flushed..self.bytes_written]
    }

    pub fn get_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.bytes_flushed..self.bytes_written]
    }

    pub fn shrink(&mut self) {
        if self.bytes_flushed > 0 {
            // Move any data that remains to be flushed to the beginning of the buffer,
            // if necessary.
            self.buf
                .copy_within(self.bytes_flushed..self.bytes_written, 0);
            self.bytes_written -= self.bytes_flushed;
            self.bytes_flushed = 0
        }

        // Drop excess capacity.
        self.buf
            .truncate(cmp::max(self.bytes_written, DEFAULT_BUF_SIZE));
        self.buf.shrink_to(DEFAULT_BUF_SIZE);
    }

    fn consume(&mut self, amt: usize) {
        let new_bytes_flushed = self
            .bytes_flushed
            .checked_add(amt)
            .expect("self.bytes_flushed + amt overflowed");

        assert!(new_bytes_flushed <= self.bytes_written);

        self.bytes_flushed = new_bytes_flushed;

        if self.bytes_flushed == self.bytes_written {
            // Reset cursors to zero if we've consumed the whole buffer
            self.bytes_flushed = 0;
            self.bytes_written = 0;
        }

        self.sanity_check();
    }
}

impl ReadBuffer {
    async fn read(&mut self, len: usize, socket: &mut impl Socket) -> io::Result<()> {
        // Because of how `BytesMut` works, we should only be shifting capacity back and forth
        // between `read` and `available` unless we have to read an oversize message.
        while self.read.len() < len {
            self.reserve(len - self.read.len());

            let read = socket.read(&mut self.available).await?;

            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "expected to read {} bytes, got {} bytes at EOF",
                        len,
                        self.read.len()
                    ),
                ));
            }

            self.advance(read);
        }

        Ok(())
    }

    fn reserve(&mut self, amt: usize) {
        if amt > self.available.capacity() {
            self.available.reserve(amt - self.available.len());
            self.oversized |= self.available.capacity() > DEFAULT_BUF_SIZE;
        }
    }

    fn advance(&mut self, amt: usize) {
        self.read.unsplit(self.available.split_to(amt));
        self.oversized |= self.read.capacity() > DEFAULT_BUF_SIZE;
    }

    fn shrink(&mut self) {
        if self.oversized {
            // Both views can retain an oversized allocation even after they have been
            // split down to small slices. Leave caller-owned views alone, but detach
            // both of our views, copying only unread data.
            let mut read = BytesMut::with_capacity(self.read.len());
            read.extend_from_slice(&self.read);
            self.read = read;
            self.available = BytesMut::with_capacity(DEFAULT_BUF_SIZE);
            self.oversized = self.read.capacity() > DEFAULT_BUF_SIZE;
        }
    }
}

#[cfg(all(test, feature = "_rt-tokio"))]
mod tests {
    use super::*;
    use crate::io::ReadBuf;
    use std::task::{Context, Poll};

    #[derive(Default)]
    struct TestSocket {
        writes: Vec<u8>,
        input: &'static [u8],
        interrupt_write: bool,
        interrupt_read: bool,
        zero_write: bool,
    }

    impl Socket for TestSocket {
        fn try_read(&mut self, buf: &mut dyn ReadBuf) -> io::Result<usize> {
            if std::mem::take(&mut self.interrupt_read) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = self.input.len().min(buf.remaining_mut());
            buf.put_slice(&self.input[..count]);
            self.input = &self.input[count..];
            Ok(count)
        }

        fn try_write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.interrupt_write) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if std::mem::take(&mut self.zero_write) {
                return Ok(0);
            }
            self.writes.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn poll_read_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_write_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn shrink_keeps_empty_and_small_write_buffers_usable() {
        let mut socket = BufferedSocket::new(TestSocket::default());
        socket.shrink_buffers();
        let buf = socket.write_buffer_mut();
        assert_eq!(buf.buf_mut().capacity(), DEFAULT_BUF_SIZE);
        assert!(!buf.is_full());

        buf.put_slice(b"hello");
        buf.consume(2);
        buf.shrink();
        assert_eq!(buf.buf_mut().capacity(), DEFAULT_BUF_SIZE);
        assert_eq!(buf.get(), b"llo");
        assert!(!buf.is_full());

        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let buf = socket.write_buffer_mut();
                assert_eq!(buf.read_from(&b" world"[..]).await.unwrap(), 6);
                assert_eq!(buf.get(), b"llo world");
                socket.flush().await.unwrap();
            });
        assert_eq!(socket.into_inner().writes, b"llo world");
    }

    #[test]
    fn zero_write_is_an_error_and_interruptions_can_be_retried() {
        let mut socket = BufferedSocket::new(TestSocket {
            input: b"pong",
            interrupt_write: true,
            interrupt_read: true,
            zero_write: true,
            ..TestSocket::default()
        });
        socket.write_buffer_mut().put_slice(b"ping");
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                assert_eq!(
                    socket.flush().await.unwrap_err().kind(),
                    io::ErrorKind::WriteZero
                );
                assert_eq!(socket.write_buffer().get(), b"ping");
                socket.flush().await.unwrap();
                assert_eq!(&socket.read_buffered(4).await.unwrap()[..], b"pong");
            });
        assert_eq!(socket.into_inner().writes, b"ping");
    }

    #[test]
    fn read_reservation_and_shrink_handle_split_large_allocations() {
        let mut buf = BufferedSocket::new(TestSocket::default()).read_buf;
        buf.reserve(DEFAULT_BUF_SIZE + 128);
        assert!(buf.available.capacity() >= DEFAULT_BUF_SIZE + 128);
        buf.available.resize(DEFAULT_BUF_SIZE + 128, 0);
        buf.available[DEFAULT_BUF_SIZE..DEFAULT_BUF_SIZE + 4].copy_from_slice(b"tail");
        buf.advance(DEFAULT_BUF_SIZE + 4);
        let owner = buf.read.split_to(DEFAULT_BUF_SIZE);
        assert!(buf.available.capacity() <= DEFAULT_BUF_SIZE);
        assert!(buf.read.capacity() <= DEFAULT_BUF_SIZE);
        assert!(buf.oversized);
        buf.shrink();
        assert_eq!(&buf.read[..], b"tail");
        assert_eq!(buf.available.capacity(), DEFAULT_BUF_SIZE);
        assert!(!buf.oversized);
        assert_eq!(owner.len(), DEFAULT_BUF_SIZE);
    }
}

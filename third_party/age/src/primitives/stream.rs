//! I/O helper structs for age file encryption and decryption.

use age_core::secrecy::{ExposeSecret, SecretSlice};
use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, KeyInit, KeySizeUser, array::Array},
};
use pin_project::pin_project;
use std::cmp;
use std::io::{self, Read, Seek, SeekFrom, Write};
use zeroize::{Zeroize, Zeroizing};

#[cfg(feature = "async")]
use futures::{
    io::{AsyncRead, AsyncWrite, Error},
    ready,
    task::{Context, Poll},
};
#[cfg(feature = "async")]
use std::pin::Pin;

pub(crate) const CHUNK_SIZE: usize = 64 * 1024;
pub(crate) const TAG_SIZE: usize = 16;
const ENCRYPTED_CHUNK_SIZE: usize = CHUNK_SIZE + TAG_SIZE;

pub(crate) struct PayloadKey(pub(crate) Array<u8, <ChaCha20Poly1305 as KeySizeUser>::KeySize>);

impl Drop for PayloadKey {
    fn drop(&mut self) {
        self.0.as_mut_slice().zeroize();
    }
}

/// The nonce used in age's STREAM encryption.
///
/// Structured as an 11 bytes of big endian counter, and 1 byte of last block flag
/// (`0x00 / 0x01`). We store this in the lower 12 bytes of a `u128`.
#[derive(Clone, Copy, Default)]
struct Nonce(u128);

impl Nonce {
    /// Unsets last-chunk flag.
    fn set_counter(&mut self, val: u64) {
        self.0 = u128::from(val) << 8;
    }

    fn increment_counter(&mut self) {
        // Increment the 11-byte counter
        self.0 += 1 << 8;
        if self.0 >> (8 * 12) != 0 {
            panic!("We overflowed the nonce!");
        }
    }

    fn is_last(&self) -> bool {
        self.0 & 1 != 0
    }

    fn set_last(&mut self, last: bool) -> Result<(), ()> {
        if !self.is_last() {
            self.0 |= u128::from(last);
            Ok(())
        } else {
            Err(())
        }
    }

    fn to_bytes(self) -> [u8; 12] {
        self.0.to_be_bytes()[4..]
            .try_into()
            .expect("slice is correct length")
    }
}

struct EncryptedChunk {
    bytes: Vec<u8>,
    offset: usize,
}

/// `STREAM[key](plaintext)`
///
/// The [STREAM] construction for online authenticated encryption, instantiated with
/// ChaCha20-Poly1305 in 64KiB chunks, and a nonce structure of 11 bytes of big endian
/// counter, and 1 byte of last block flag (0x00 / 0x01).
///
/// [STREAM]: https://eprint.iacr.org/2015/189.pdf
pub(crate) struct Stream {
    aead: ChaCha20Poly1305,
    nonce: Nonce,
}

impl Stream {
    fn new(key: PayloadKey) -> Self {
        Stream {
            aead: ChaCha20Poly1305::new(&key.0),
            nonce: Nonce::default(),
        }
    }

    /// Wraps `STREAM` encryption under the given `key` around a writer.
    ///
    /// `key` must **never** be repeated across multiple streams. In `age` this is
    /// achieved by deriving the key with [`HKDF`] from both a random file key and a
    /// random nonce.
    ///
    /// [`HKDF`]: age_core::primitives::hkdf
    pub(crate) fn encrypt<W: Write>(key: PayloadKey, inner: W) -> StreamWriter<W> {
        StreamWriter {
            stream: Self::new(key),
            inner,
            chunk: Zeroizing::new(Vec::with_capacity(CHUNK_SIZE)),
            encrypted_chunk: None,
            #[cfg(feature = "async")]
            closing: false,
            #[cfg(feature = "async")]
            closed: false,
        }
    }

    /// Wraps `STREAM` encryption under the given `key` around a writer.
    ///
    /// `key` must **never** be repeated across multiple streams. In `age` this is
    /// achieved by deriving the key with [`HKDF`] from both a random file key and a
    /// random nonce.
    ///
    /// [`HKDF`]: age_core::primitives::hkdf
    #[cfg(feature = "async")]
    #[cfg_attr(docsrs, doc(cfg(feature = "async")))]
    pub(crate) fn encrypt_async<W: AsyncWrite>(key: PayloadKey, inner: W) -> StreamWriter<W> {
        StreamWriter {
            stream: Self::new(key),
            inner,
            chunk: Zeroizing::new(Vec::with_capacity(CHUNK_SIZE)),
            encrypted_chunk: None,
            closing: false,
            closed: false,
        }
    }

    /// Wraps `STREAM` decryption under the given `key` around a reader.
    ///
    /// `key` must **never** be repeated across multiple streams. In `age` this is
    /// achieved by deriving the key with [`HKDF`] from both a random file key and a
    /// random nonce.
    ///
    /// [`HKDF`]: age_core::primitives::hkdf
    pub(crate) fn decrypt<R: Read>(key: PayloadKey, inner: R) -> StreamReader<R> {
        StreamReader {
            stream: Self::new(key),
            inner,
            encrypted_chunk: vec![0; ENCRYPTED_CHUNK_SIZE],
            encrypted_pos: 0,
            start: StartPos::Implicit(0),
            plaintext_len: None,
            cur_plaintext_pos: 0,
            chunk: None,
        }
    }

    /// Wraps `STREAM` decryption under the given `key` around a reader.
    ///
    /// `key` must **never** be repeated across multiple streams. In `age` this is
    /// achieved by deriving the key with [`HKDF`] from both a random file key and a
    /// random nonce.
    ///
    /// [`HKDF`]: age_core::primitives::hkdf
    #[cfg(feature = "async")]
    #[cfg_attr(docsrs, doc(cfg(feature = "async")))]
    pub(crate) fn decrypt_async<R: AsyncRead>(key: PayloadKey, inner: R) -> StreamReader<R> {
        StreamReader {
            stream: Self::new(key),
            inner,
            encrypted_chunk: vec![0; ENCRYPTED_CHUNK_SIZE],
            encrypted_pos: 0,
            start: StartPos::Implicit(0),
            plaintext_len: None,
            cur_plaintext_pos: 0,
            chunk: None,
        }
    }

    fn encrypt_chunk(&mut self, chunk: &[u8], last: bool) -> io::Result<Vec<u8>> {
        assert!(chunk.len() <= CHUNK_SIZE);

        self.nonce.set_last(last).map_err(|_| {
            io::Error::new(io::ErrorKind::WriteZero, "last chunk has been processed")
        })?;

        let encrypted = self
            .aead
            .encrypt(&self.nonce.to_bytes().into(), chunk)
            .expect("we will never hit chacha20::MAX_BLOCKS because of the chunk size");
        self.nonce.increment_counter();

        Ok(encrypted)
    }

    fn decrypt_chunk(&mut self, chunk: &[u8], last: bool) -> io::Result<SecretSlice<u8>> {
        assert!(chunk.len() <= ENCRYPTED_CHUNK_SIZE);

        let mut nonce = self.nonce;
        nonce.set_last(last).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "last chunk has been processed")
        })?;

        let decrypted = self
            .aead
            .decrypt(&nonce.to_bytes().into(), chunk)
            .map(SecretSlice::from)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "decryption error"))?;
        nonce.increment_counter();
        self.nonce = nonce;

        Ok(decrypted)
    }

    fn is_complete(&self) -> bool {
        self.nonce.is_last()
    }
}

/// Writes an encrypted age file.
#[pin_project(project = StreamWriterProj)]
pub struct StreamWriter<W> {
    stream: Stream,
    #[pin]
    inner: W,
    chunk: Zeroizing<Vec<u8>>,
    encrypted_chunk: Option<EncryptedChunk>,
    #[cfg(feature = "async")]
    closing: bool,
    #[cfg(feature = "async")]
    closed: bool,
}

fn check_write_progress(n: usize) -> io::Result<usize> {
    if n == 0 {
        Err(io::ErrorKind::WriteZero.into())
    } else {
        Ok(n)
    }
}

fn queue_chunk(
    stream: &mut Stream,
    chunk: &mut Zeroizing<Vec<u8>>,
    pending: &mut Option<EncryptedChunk>,
    last: bool,
) -> io::Result<()> {
    debug_assert!(pending.is_none());
    *pending = Some(EncryptedChunk {
        bytes: stream.encrypt_chunk(chunk, last)?,
        offset: 0,
    });
    chunk.zeroize();
    Ok(())
}

fn accept_plaintext(
    stream: &mut Stream,
    chunk: &mut Zeroizing<Vec<u8>>,
    pending: &mut Option<EncryptedChunk>,
    buf: &[u8],
) -> io::Result<usize> {
    if chunk.len() == CHUNK_SIZE {
        // Commit the old chunk as non-final only when also accepting plaintext for
        // the next chunk. No fallible I/O can split these two actions.
        queue_chunk(stream, chunk, pending, false)?;
    }
    let n = cmp::min(CHUNK_SIZE - chunk.len(), buf.len());
    chunk.extend_from_slice(&buf[..n]);
    Ok(n)
}

impl<W: Write> StreamWriter<W> {
    fn flush_chunk(&mut self) -> io::Result<()> {
        if let Some(chunk) = &mut self.encrypted_chunk {
            while chunk.offset < chunk.bytes.len() {
                match self.inner.write(&chunk.bytes[chunk.offset..]) {
                    Ok(n) => chunk.offset += check_write_progress(n)?,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            self.encrypted_chunk = None;
        }
        Ok(())
    }

    /// Writes the final chunk of the age file.
    ///
    /// You **MUST** call `finish` when you are done writing, in order to finish the
    /// encryption process. Failing to call `finish` will result in a truncated file that
    /// will fail to decrypt.
    pub fn finish(mut self) -> io::Result<W> {
        self.flush_chunk()?;
        if !self.stream.is_complete() {
            queue_chunk(
                &mut self.stream,
                &mut self.chunk,
                &mut self.encrypted_chunk,
                true,
            )?;
            self.flush_chunk()?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for StreamWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        #[cfg(feature = "async")]
        if self.closing {
            return Err(io::ErrorKind::WriteZero.into());
        }

        self.flush_chunk()?;
        accept_plaintext(
            &mut self.stream,
            &mut self.chunk,
            &mut self.encrypted_chunk,
            buf,
        )
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_chunk()?;
        self.inner.flush()
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<W: AsyncWrite> StreamWriter<W> {
    fn poll_flush_chunk(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let StreamWriterProj {
            mut inner,
            encrypted_chunk,
            ..
        } = self.project();

        if let Some(chunk) = encrypted_chunk {
            while chunk.offset < chunk.bytes.len() {
                let n = ready!(inner.as_mut().poll_write(cx, &chunk.bytes[chunk.offset..]))?;
                chunk.offset += check_write_progress(n)?;
            }
            *encrypted_chunk = None;
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<W: AsyncWrite> AsyncWrite for StreamWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if self.closing {
            return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
        }

        ready!(self.as_mut().poll_flush_chunk(cx))?;
        let this = self.project();
        Poll::Ready(accept_plaintext(
            this.stream,
            this.chunk,
            this.encrypted_chunk,
            buf,
        ))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush_chunk(cx))?;
        self.project().inner.poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.closed {
            return Poll::Ready(Ok(()));
        }
        *self.as_mut().project().closing = true;
        ready!(self.as_mut().poll_flush_chunk(cx))?;
        if !self.stream.is_complete() {
            let this = self.as_mut().project();
            queue_chunk(this.stream, this.chunk, this.encrypted_chunk, true)?;
            ready!(self.as_mut().poll_flush_chunk(cx))?;
        }
        let this = self.project();
        ready!(this.inner.poll_close(cx))?;
        *this.closed = true;
        Poll::Ready(Ok(()))
    }
}

/// The position in the underlying reader corresponding to the start of the stream.
///
/// To impl Seek for StreamReader, we need to know the point in the reader corresponding
/// to the first byte of the stream. But we can't query the reader for its current
/// position without having a specific constructor for `R: Read + Seek`, which makes the
/// higher-level API more complex. Instead, we count the number of bytes that have been
/// read from the reader until we first need to seek, and then inside `impl Seek` we can
/// query the reader's current position and figure out where the start was.
enum StartPos {
    /// An offset that we can subtract from the current position.
    Implicit(u64),
    /// The precise start position.
    Explicit(u64),
}

/// Provides access to a decrypted age file.
#[pin_project]
pub struct StreamReader<R> {
    stream: Stream,
    #[pin]
    inner: R,
    encrypted_chunk: Vec<u8>,
    encrypted_pos: usize,
    start: StartPos,
    plaintext_len: Option<u64>,
    cur_plaintext_pos: u64,
    chunk: Option<SecretSlice<u8>>,
}

fn invalid_stream_position() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid STREAM seek position")
}

impl<R> StreamReader<R> {
    fn at_known_eof(&self) -> bool {
        self.plaintext_len
            .is_some_and(|len| self.cur_plaintext_pos >= len)
    }

    fn decrypt_chunk(&mut self) -> io::Result<()> {
        let chunk = &self.encrypted_chunk[..self.encrypted_pos];

        if chunk.is_empty() {
            if !self.stream.is_complete() {
                // Stream has ended before seeing the last chunk.
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "age file is truncated",
                ));
            }
        } else {
            // This check works for all cases except when the age file is an integer
            // multiple of the chunk size. In that case, we try decrypting twice on a
            // decryption failure.
            let last = chunk.len() < ENCRYPTED_CHUNK_SIZE;

            self.chunk = match (self.stream.decrypt_chunk(chunk, last), last) {
                (Ok(chunk), _)
                    if chunk.expose_secret().is_empty() && self.cur_plaintext_pos > 0 =>
                {
                    assert!(last);
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        crate::fl!("err-stream-last-chunk-empty"),
                    ));
                }
                (Ok(chunk), _) => Some(chunk),
                (Err(_), false) => Some(self.stream.decrypt_chunk(chunk, true)?),
                (Err(e), true) => return Err(e),
            };
        }

        // Commit these bytes only after successful decoding.
        if let StartPos::Implicit(offset) = &mut self.start {
            *offset = offset
                .checked_add(self.encrypted_pos as u64)
                .ok_or_else(invalid_stream_position)?;
        }
        self.encrypted_pos = 0;

        Ok(())
    }

    fn read_from_chunk(&mut self, buf: &mut [u8]) -> usize {
        if self.chunk.is_none() {
            return 0;
        }

        let chunk = self.chunk.as_ref().unwrap();
        let cur_chunk_offset = self.cur_plaintext_pos as usize % CHUNK_SIZE;

        if cur_chunk_offset >= chunk.expose_secret().len() {
            return 0;
        }
        let to_read = cmp::min(chunk.expose_secret().len() - cur_chunk_offset, buf.len());

        buf[..to_read]
            .copy_from_slice(&chunk.expose_secret()[cur_chunk_offset..cur_chunk_offset + to_read]);
        self.cur_plaintext_pos += to_read as u64;
        if to_read > 0 && self.cur_plaintext_pos % CHUNK_SIZE as u64 == 0 {
            // We've finished with the current chunk.
            self.chunk = None;
        }

        to_read
    }
}

impl<R: Read> StreamReader<R> {
    fn ensure_chunk_loaded(&mut self) -> io::Result<()> {
        if self.chunk.is_none() {
            while self.encrypted_pos < ENCRYPTED_CHUNK_SIZE {
                match self
                    .inner
                    .read(&mut self.encrypted_chunk[self.encrypted_pos..])
                {
                    Ok(0) => break,
                    Ok(n) => self.encrypted_pos += n,
                    Err(e) => match e.kind() {
                        io::ErrorKind::Interrupted => (),
                        _ => return Err(e),
                    },
                }
            }
            self.decrypt_chunk()?;
        }
        Ok(())
    }
}

impl<R: Read> Read for StreamReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.at_known_eof() {
            return Ok(0);
        }
        self.ensure_chunk_loaded()?;
        Ok(self.read_from_chunk(buf))
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<R: AsyncRead + Unpin> AsyncRead for StreamReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut [u8],
    ) -> Poll<Result<usize, Error>> {
        if buf.is_empty() || self.at_known_eof() {
            return Poll::Ready(Ok(0));
        }
        if self.chunk.is_none() {
            while self.encrypted_pos < ENCRYPTED_CHUNK_SIZE {
                let this = self.as_mut().project();
                match ready!(
                    this.inner
                        .poll_read(cx, &mut this.encrypted_chunk[*this.encrypted_pos..])
                ) {
                    Ok(0) => break,
                    Ok(n) => self.encrypted_pos += n,
                    Err(e) => match e.kind() {
                        io::ErrorKind::Interrupted => (),
                        _ => return Poll::Ready(Err(e)),
                    },
                }
            }
            self.decrypt_chunk()?;
        }

        Poll::Ready(Ok(self.read_from_chunk(buf)))
    }
}

impl<R: Read + Seek> StreamReader<R> {
    fn start(&mut self) -> io::Result<u64> {
        match self.start {
            StartPos::Implicit(offset) => {
                let current = self.inner.stream_position()?;
                let start = current
                    .checked_sub(offset)
                    .and_then(|p| p.checked_sub(self.encrypted_pos as u64))
                    .ok_or_else(invalid_stream_position)?;

                // Cache the start for future calls.
                self.start = StartPos::Explicit(start);

                Ok(start)
            }
            StartPos::Explicit(start) => Ok(start),
        }
    }

    /// Returns the length of the plaintext
    fn len(&mut self) -> io::Result<u64> {
        match self.plaintext_len {
            None => {
                // Cache the current position and nonce, and then grab the start and end
                // ciphertext positions.
                let cur_pos = self.inner.stream_position()?;
                let cur_nonce = self.stream.nonce.0;
                let ct_start = self.start()?;
                let measured = (|| -> io::Result<u64> {
                    let invalid_tail = || {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Last chunk is invalid, stream might be truncated",
                        )
                    };
                    let ct_end = self.inner.seek(SeekFrom::End(0))?;
                    let ct_len = ct_end.checked_sub(ct_start).ok_or_else(invalid_tail)?;
                    let num_chunks = ct_len.div_ceil(ENCRYPTED_CHUNK_SIZE as u64);
                    let non_last_chunks = num_chunks.checked_sub(1).ok_or_else(invalid_tail)?;
                    // This product is strictly smaller than the measured length.
                    let bytes_before_last = non_last_chunks * ENCRYPTED_CHUNK_SIZE as u64;
                    let last_chunk_len = (ct_len - bytes_before_last) as usize;
                    let mut last_chunk = vec![0; last_chunk_len];
                    self.inner
                        .seek(SeekFrom::Start(ct_start + bytes_before_last))?;
                    self.inner.read_exact(&mut last_chunk).map_err(|e| {
                        if e.kind() == io::ErrorKind::UnexpectedEof {
                            invalid_tail()
                        } else {
                            e
                        }
                    })?;
                    let mut extra = [0];
                    loop {
                        match self.inner.read(&mut extra) {
                            Ok(0) => break,
                            Ok(_) => return Err(invalid_tail()),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    self.stream.nonce.set_counter(non_last_chunks);
                    let last_plaintext =
                        self.stream.decrypt_chunk(&last_chunk, true).map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Last chunk is invalid, stream might be truncated",
                            )
                        })?;
                    if num_chunks > 1 && last_plaintext.expose_secret().is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            crate::fl!("err-stream-last-chunk-empty"),
                        ));
                    }
                    Ok(ct_len - num_chunks * TAG_SIZE as u64)
                })();
                // Preserve the reader state even if the last chunk is invalid.
                self.stream.nonce = Nonce(cur_nonce);
                self.inner.seek(SeekFrom::Start(cur_pos))?;
                let pt_len = measured?;

                // Cache the length for future calls.
                self.plaintext_len = Some(pt_len);

                Ok(pt_len)
            }
            Some(pt_len) => Ok(pt_len),
        }
    }
    fn seek_past_end(&mut self, target: u64) -> io::Result<bool> {
        if target < self.len()? {
            return Ok(false);
        }
        self.cur_plaintext_pos = target;
        self.chunk = None;
        Ok(true)
    }
}

impl<R: Read + Seek> Seek for StreamReader<R> {
    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.cur_plaintext_pos)
    }

    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let target_pos = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(0) => return self.stream_position(),
            SeekFrom::Current(offset) => self
                .cur_plaintext_pos
                .checked_add_signed(offset)
                .ok_or_else(invalid_stream_position)?,
            SeekFrom::End(offset) => self
                .len()?
                .checked_add_signed(offset)
                .ok_or_else(invalid_stream_position)?,
        };

        let target_chunk_index = target_pos / CHUNK_SIZE as u64;
        let target_chunk_offset = target_pos % CHUNK_SIZE as u64;

        if target_chunk_index == self.cur_plaintext_pos / CHUNK_SIZE as u64 && self.chunk.is_some()
        {
            self.cur_plaintext_pos = target_pos;
            return Ok(target_pos);
        }

        if target_pos == self.cur_plaintext_pos
            && self.encrypted_pos == 0
            && !matches!(pos, SeekFrom::End(_))
        {
            return Ok(target_pos);
        }

        // Aligned seeks don't load a chunk, so explicitly validate whether the
        // target is at or beyond EOF. Unaligned seeks only need a length probe if
        // the target chunk doesn't exist.
        if target_chunk_index > 0
            && (target_chunk_offset == 0 || self.plaintext_len.is_some())
            && self.seek_past_end(target_pos)?
        {
            return Ok(target_pos);
        }

        let start = self.start()?;
        let physical = target_chunk_index
            .checked_mul(ENCRYPTED_CHUNK_SIZE as u64)
            .and_then(|offset| start.checked_add(offset));
        let Some(physical) = physical else {
            if self.seek_past_end(target_pos)? {
                return Ok(target_pos);
            }
            return Err(invalid_stream_position());
        };

        if let Err(e) = self.inner.seek(SeekFrom::Start(physical)) {
            if target_chunk_index > 0
                && e.kind() == io::ErrorKind::UnexpectedEof
                && self.seek_past_end(target_pos)?
            {
                return Ok(target_pos);
            }
            return Err(e);
        }
        self.chunk = None;
        self.encrypted_pos = 0;
        self.stream.nonce.set_counter(target_chunk_index);
        self.cur_plaintext_pos = target_chunk_index * CHUNK_SIZE as u64;

        if target_chunk_offset > 0 {
            if let Err(e) = self.ensure_chunk_loaded() {
                if target_chunk_index == 0
                    || self.encrypted_pos != 0
                    || e.kind() != io::ErrorKind::UnexpectedEof
                    || !self.seek_past_end(target_pos)?
                {
                    return Err(e);
                }
            }
            self.cur_plaintext_pos = target_pos;
        }
        Ok(target_pos)
    }
}

#[cfg(test)]
mod tests {
    use age_core::secrecy::ExposeSecret;
    use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};

    use super::{CHUNK_SIZE, PayloadKey, Stream, TAG_SIZE};

    #[test]
    fn writer_flush_and_reuse_preserves_plaintext() {
        let first = vec![0x41; CHUNK_SIZE];
        let second = vec![0x42; CHUNK_SIZE + 7];
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), Vec::new());
        writer.write_all(&first).unwrap();
        writer.flush().unwrap();
        writer.write_all(&second).unwrap();
        let encrypted = writer.finish().unwrap();

        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), encrypted.as_slice());
        let mut plaintext = Vec::new();
        reader.read_to_end(&mut plaintext).unwrap();
        assert_eq!(plaintext, [first, second].concat());
    }

    #[cfg(feature = "async")]
    use futures::{
        io::{AsyncRead, AsyncWrite},
        pin_mut,
        task::Poll,
    };
    #[cfg(feature = "async")]
    use futures_test::task::noop_context;

    #[test]
    fn chunk_round_trip() {
        let data = vec![42; CHUNK_SIZE];

        let encrypted = {
            let mut s = Stream::new(PayloadKey([7; 32].into()));
            s.encrypt_chunk(&data, false).unwrap()
        };

        let decrypted = {
            let mut s = Stream::new(PayloadKey([7; 32].into()));
            s.decrypt_chunk(&encrypted, false).unwrap()
        };

        assert_eq!(decrypted.expose_secret(), &data);
    }

    #[test]
    fn last_chunk_round_trip() {
        let data = vec![42; CHUNK_SIZE];

        let encrypted = {
            let mut s = Stream::new(PayloadKey([7; 32].into()));
            let res = s.encrypt_chunk(&data, true).unwrap();

            // Further calls return an error
            assert_eq!(
                s.encrypt_chunk(&data, false).unwrap_err().kind(),
                io::ErrorKind::WriteZero
            );
            assert_eq!(
                s.encrypt_chunk(&data, true).unwrap_err().kind(),
                io::ErrorKind::WriteZero
            );

            res
        };

        let decrypted = {
            let mut s = Stream::new(PayloadKey([7; 32].into()));
            let res = s.decrypt_chunk(&encrypted, true).unwrap();

            // Further calls return an error
            match s.decrypt_chunk(&encrypted, false) {
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
                _ => panic!("Expected error"),
            }
            match s.decrypt_chunk(&encrypted, true) {
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
                _ => panic!("Expected error"),
            }

            res
        };

        assert_eq!(decrypted.expose_secret(), &data);
    }

    fn stream_round_trip(data: &[u8]) {
        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(data).unwrap();
            w.finish().unwrap();
        };

        let decrypted = {
            let mut buf = vec![];
            let mut r = Stream::decrypt(PayloadKey([7; 32].into()), &encrypted[..]);
            r.read_to_end(&mut buf).unwrap();
            buf
        };

        assert_eq!(decrypted, data);
    }

    /// Check that we can encrypt an empty slice.
    ///
    /// This is the sole exception to the "last chunk must be non-empty" rule.
    #[test]
    fn stream_round_trip_empty() {
        stream_round_trip(&[]);
    }

    #[test]
    fn seek_from_end_rejects_empty_last_chunk_after_full_chunk() {
        let mut stream = Stream::new(PayloadKey([7; 32].into()));
        let mut encrypted = stream.encrypt_chunk(&vec![42; CHUNK_SIZE], false).unwrap();
        encrypted.extend_from_slice(&stream.encrypt_chunk(&[], true).unwrap());

        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(encrypted));
        assert_eq!(
            reader.seek(SeekFrom::End(0)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut empty = Vec::new();
        Stream::encrypt(PayloadKey([7; 32].into()), &mut empty)
            .finish()
            .unwrap();
        let mut empty_reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(empty));
        assert_eq!(empty_reader.seek(SeekFrom::End(0)).unwrap(), 0);
    }

    #[test]
    fn stream_round_trip_short() {
        stream_round_trip(&[42; 1024]);
    }

    #[test]
    fn stream_round_trip_chunk() {
        stream_round_trip(&[42; CHUNK_SIZE]);
    }

    #[test]
    fn stream_round_trip_long() {
        stream_round_trip(&[42; 100 * 1024]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_writer_flush_reuse_and_close() {
        let first = vec![0x41; CHUNK_SIZE];
        let mut encrypted = Vec::new();
        {
            let writer = Stream::encrypt_async(PayloadKey([7; 32].into()), &mut encrypted);
            pin_mut!(writer);
            let mut cx = noop_context();
            assert!(
                matches!(writer.as_mut().poll_write(&mut cx, &first), Poll::Ready(Ok(n)) if n == CHUNK_SIZE)
            );
            assert!(matches!(
                writer.as_mut().poll_flush(&mut cx),
                Poll::Ready(Ok(()))
            ));
            assert!(matches!(
                writer.as_mut().poll_write(&mut cx, b"next"),
                Poll::Ready(Ok(4))
            ));
            assert!(matches!(
                writer.as_mut().poll_close(&mut cx),
                Poll::Ready(Ok(()))
            ));
        }
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), encrypted.as_slice());
        let mut plaintext = Vec::new();
        reader.read_to_end(&mut plaintext).unwrap();
        assert_eq!(plaintext, [first, b"next".to_vec()].concat());
    }

    #[cfg(feature = "async")]
    fn stream_async_round_trip(data: &[u8]) {
        let mut encrypted = vec![];
        {
            let w = Stream::encrypt_async(PayloadKey([7; 32].into()), &mut encrypted);
            pin_mut!(w);

            let mut cx = noop_context();

            let mut tmp = data;
            loop {
                match w.as_mut().poll_write(&mut cx, tmp) {
                    Poll::Ready(Ok(0)) => break,
                    Poll::Ready(Ok(written)) => tmp = &tmp[written..],
                    Poll::Ready(Err(e)) => panic!("Unexpected error: {e}"),
                    Poll::Pending => panic!("Unexpected Pending"),
                }
            }
            match w.as_mut().poll_close(&mut cx) {
                Poll::Ready(Ok(())) => (),
                Poll::Ready(Err(e)) => panic!("Unexpected error: {e}"),
                Poll::Pending => panic!("Unexpected Pending"),
            }
        };

        let decrypted = {
            let mut buf = vec![];
            let r = Stream::decrypt_async(PayloadKey([7; 32].into()), &encrypted[..]);
            pin_mut!(r);

            let mut cx = noop_context();

            let mut tmp = [0; 4096];
            loop {
                match r.as_mut().poll_read(&mut cx, &mut tmp) {
                    Poll::Ready(Ok(0)) => break buf,
                    Poll::Ready(Ok(read)) => buf.extend_from_slice(&tmp[..read]),
                    Poll::Ready(Err(e)) => panic!("Unexpected error: {e}"),
                    Poll::Pending => panic!("Unexpected Pending"),
                }
            }
        };

        assert_eq!(decrypted, data);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_round_trip_short() {
        stream_async_round_trip(&[42; 1024]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_round_trip_chunk() {
        stream_async_round_trip(&[42; CHUNK_SIZE]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_round_trip_long() {
        stream_async_round_trip(&[42; 100 * 1024]);
    }

    #[cfg(feature = "async")]
    fn stream_async_io_copy(data: &[u8]) {
        use futures::AsyncWriteExt;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut encrypted = vec![];
        let result = runtime.block_on(async {
            let mut w = Stream::encrypt_async(PayloadKey([7; 32].into()), &mut encrypted);
            match futures::io::copy(data, &mut w).await {
                Ok(written) => {
                    w.close().await.unwrap();
                    Ok(written)
                }
                Err(e) => Err(e),
            }
        });

        match result {
            Ok(written) => assert_eq!(written, data.len() as u64),
            Err(e) => panic!("Unexpected error: {e}"),
        }

        let decrypted = {
            let mut buf = vec![];
            let result = runtime.block_on(async {
                let r = Stream::decrypt_async(PayloadKey([7; 32].into()), &encrypted[..]);
                futures::io::copy(r, &mut buf).await
            });

            match result {
                Ok(written) => assert_eq!(written, data.len() as u64),
                Err(e) => panic!("Unexpected error: {e}"),
            }

            buf
        };

        assert_eq!(decrypted, data);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_io_copy_short() {
        stream_async_io_copy(&[42; 1024]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_io_copy_chunk() {
        stream_async_io_copy(&[42; CHUNK_SIZE]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn stream_async_io_copy_long() {
        stream_async_io_copy(&[42; 100 * 1024]);
    }

    #[test]
    fn stream_fails_to_decrypt_truncated_file() {
        let data = vec![42; 2 * CHUNK_SIZE];

        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(&data).unwrap();
            // Forget to call w.finish()!
        };

        let mut buf = vec![];
        let mut r = Stream::decrypt(PayloadKey([7; 32].into()), &encrypted[..]);
        assert_eq!(
            r.read_to_end(&mut buf).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn seek_beyond_short_final_chunk_returns_eof() {
        for data in &[&b""[..], &b"short"[..]] {
            let mut encrypted = Vec::new();
            let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            writer.write_all(data).unwrap();
            writer.finish().unwrap();

            let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(encrypted));
            for pos in [8, 9] {
                assert_eq!(reader.seek(SeekFrom::Start(pos)).unwrap(), pos);
                assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            }

            reader.seek(SeekFrom::Start(0)).unwrap();
            let mut plaintext = Vec::new();
            reader.read_to_end(&mut plaintext).unwrap();
            assert_eq!(plaintext, *data);
        }
    }

    #[test]
    fn stream_seeking() {
        let mut data = vec![0; 100 * 1024];
        for (i, b) in data.iter_mut().enumerate() {
            *b = i as u8;
        }

        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(&data).unwrap();
            w.finish().unwrap();
        };

        let mut r = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(encrypted));

        // Read through into the second chunk
        let mut buf = vec![0; 100];
        for i in 0..700 {
            r.read_exact(&mut buf).unwrap();
            assert_eq!(&buf[..], &data[100 * i..100 * (i + 1)]);
        }

        // Seek back into the first chunk
        r.seek(SeekFrom::Start(250)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[250..350]);

        // Seek forwards within this chunk
        r.seek(SeekFrom::Current(510)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[860..960]);

        // Seek backwards from the end
        r.seek(SeekFrom::End(-1337)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[data.len() - 1337..data.len() - 1237]);
    }

    #[test]
    fn seek_from_end_fails_on_truncation() {
        // The plaintext is the string "hello" followed by 65536 zeros, just enough to
        // give us some bytes to play with in the second chunk.
        let mut plaintext: Vec<u8> = b"hello".to_vec();
        plaintext.extend_from_slice(&[0; 65536]);

        // Encrypt the plaintext just like the example code in the docs.
        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(&plaintext).unwrap();
            w.finish().unwrap();
        };

        // First check the correct behavior of seeks relative to EOF. Create a decrypting
        // reader, and move it one byte forward from the start, using SeekFrom::End.
        // Confirm that reading 4 bytes from that point gives us "ello", as it should.
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(&encrypted));
        let eof_relative_offset = 1_i64 - plaintext.len() as i64;
        reader.seek(SeekFrom::End(eof_relative_offset)).unwrap();
        let mut buf = [0; 4];
        reader.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ello", "This is correct.");

        // Do the same thing again, except this time truncate the ciphertext by one byte
        // first. This should cause some sort of error, instead of a successful read that
        // returns the wrong plaintext.
        let truncated_ciphertext = &encrypted[..encrypted.len() - 1];
        let mut truncated_reader = Stream::decrypt(
            PayloadKey([7; 32].into()),
            Cursor::new(truncated_ciphertext),
        );
        // Use the same seek target as above.
        match truncated_reader.seek(SeekFrom::End(eof_relative_offset)) {
            Err(e) => {
                assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                assert_eq!(
                    &e.to_string(),
                    "Last chunk is invalid, stream might be truncated",
                );
            }
            Ok(_) => panic!("This is a security issue."),
        }
    }

    #[test]
    fn seek_from_end_with_empty_fails_on_truncation() {
        // The empty plaintext means we should encrypt to a single chunk.
        let plaintext: Vec<u8> = b"".to_vec();

        // Encrypt the plaintext just like the example code in the docs.
        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(&plaintext).unwrap();
            w.finish().unwrap();
        };
        assert_eq!(encrypted.len(), TAG_SIZE);

        // Every truncated length should result in an error.
        for i in 0..TAG_SIZE {
            let truncated_ciphertext = &encrypted[..i];
            let mut truncated_reader = Stream::decrypt(
                PayloadKey([7; 32].into()),
                Cursor::new(truncated_ciphertext),
            );
            match truncated_reader.seek(SeekFrom::End(0)) {
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                    assert_eq!(
                        &e.to_string(),
                        "Last chunk is invalid, stream might be truncated",
                    );
                }
                Ok(_) => panic!("This is a security issue."),
            }
        }

        // Decrypting without truncation should show an empty file.
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(encrypted));
        assert_eq!(reader.len().unwrap(), 0);
    }

    struct FailsOnce {
        inner: Cursor<Vec<u8>>,
        failed: bool,
    }

    impl Read for FailsOnce {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.failed && self.inner.position() > 0 {
                self.failed = true;
                Err(io::Error::other("temporary read failure"))
            } else {
                let len = buf.len().min(17);
                self.inner.read(&mut buf[..len])
            }
        }
    }

    impl Seek for FailsOnce {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn retry_after_transient_read_error() {
        let data = vec![42; CHUNK_SIZE + 7];
        let mut encrypted = Vec::new();
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
        writer.write_all(&data).unwrap();
        writer.finish().unwrap();
        let inner = FailsOnce {
            inner: Cursor::new(encrypted),
            failed: false,
        };
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), inner);
        let mut byte = [0; 1];
        assert_eq!(
            reader.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], 42);
        assert_eq!(
            reader.seek(SeekFrom::Start(CHUNK_SIZE as u64)).unwrap(),
            CHUNK_SIZE as u64
        );
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], 42);
    }

    #[test]
    fn seek_after_transient_read_error() {
        let data = vec![42; CHUNK_SIZE + 7];
        let mut encrypted = Vec::new();
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
        writer.write_all(&data).unwrap();
        writer.finish().unwrap();
        let inner = FailsOnce {
            inner: Cursor::new(encrypted),
            failed: false,
        };
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), inner);
        let mut byte = [0; 1];
        assert_eq!(
            reader.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        let mut plaintext = Vec::new();
        reader.read_to_end(&mut plaintext).unwrap();
        assert_eq!(plaintext, data);
        assert_eq!(
            reader.seek(SeekFrom::Start(CHUNK_SIZE as u64)).unwrap(),
            CHUNK_SIZE as u64
        );
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], 42);
    }

    #[test]
    fn failed_length_probe_preserves_reader_state() {
        let data = vec![42; CHUNK_SIZE + 7];
        let mut encrypted = Vec::new();
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
        writer.write_all(&data).unwrap();
        writer.finish().unwrap();
        encrypted.pop();
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(encrypted));
        let mut byte = [0; 1];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(
            reader.seek(SeekFrom::End(0)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut first_chunk = vec![0; CHUNK_SIZE - 1];
        reader.read_exact(&mut first_chunk).unwrap();
        assert!(first_chunk.iter().all(|&value| value == 42));
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], 42);
    }

    #[test]
    fn seek_from_end_with_exact_chunk() {
        let plaintext: Vec<u8> = vec![42; 65536];

        // Encrypt the plaintext just like the example code in the docs.
        let mut encrypted = vec![];
        {
            let mut w = Stream::encrypt(PayloadKey([7; 32].into()), &mut encrypted);
            w.write_all(&plaintext).unwrap();
            w.finish().unwrap();
        };

        // Seek to the end of the plaintext before decrypting.
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(&encrypted));
        reader.seek(SeekFrom::End(0)).unwrap();

        // Reading should return no bytes, because we're already at EOF.
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn empty_reads_preserve_chunk_boundaries_and_past_end_seek() {
        let data = vec![42; CHUNK_SIZE + 7];
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), Vec::new());
        writer.write_all(&data).unwrap();
        let encrypted = writer.finish().unwrap();
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), Cursor::new(&encrypted));
        let mut decoded = vec![0; CHUNK_SIZE];
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        reader.read_exact(&mut decoded).unwrap();
        assert_eq!(reader.stream_position().unwrap(), CHUNK_SIZE as u64);
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        reader.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, data);
        for pos in [data.len() as u64, (CHUNK_SIZE * 2) as u64, u64::MAX] {
            assert_eq!(reader.seek(SeekFrom::Start(pos)).unwrap(), pos);
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        }
        assert_eq!(
            reader.seek(SeekFrom::Current(1)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(reader.stream_position().unwrap(), u64::MAX);
        reader.seek(SeekFrom::Start(CHUNK_SIZE as u64)).unwrap();
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        decoded.clear();
        reader.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, data[CHUNK_SIZE..]);
    }

    struct RetrySink {
        bytes: Vec<u8>,
        fail_at: Option<usize>,
    }

    impl Write for RetrySink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(at) = self.fail_at {
                if self.bytes.len() == at {
                    self.fail_at = None;
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = buf.len().min(at - self.bytes.len());
                return self.bytes.write(&buf[..n]);
            }
            self.bytes.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn sync_write_error_keeps_unwritten_ciphertext_and_input_progress() {
        for fail_at in [0, 17, CHUNK_SIZE + TAG_SIZE + 17] {
            let sink = RetrySink {
                bytes: Vec::new(),
                fail_at: Some(fail_at),
            };
            let data = vec![42; 2 * CHUNK_SIZE + 7];
            let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), sink);
            let mut offset = 0;
            let mut errors = 0;
            while offset < data.len() {
                match writer.write(&data[offset..]) {
                    Ok(n) => {
                        assert!(n > 0);
                        offset += n;
                    }
                    Err(e) => {
                        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
                        errors += 1;
                        assert_eq!(errors, 1);
                    }
                }
            }
            if errors == 0 {
                assert_eq!(
                    writer.flush().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            writer.flush().unwrap();
            let encrypted = writer.finish().unwrap().bytes;
            let mut decoded = Vec::new();
            Stream::decrypt(PayloadKey([7; 32].into()), encrypted.as_slice())
                .read_to_end(&mut decoded)
                .unwrap();
            assert_eq!(decoded, data);
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_partial_write_can_close_and_mixed_writer_drains_in_order() {
        use futures::io::{AllowStdIo, AsyncWriteExt};

        for mixed in [false, true] {
            let data = vec![42; CHUNK_SIZE + 1];
            let mut writer =
                Stream::encrypt_async(PayloadKey([7; 32].into()), AllowStdIo::new(Vec::new()));
            let mut cx = noop_context();
            assert!(matches!(
                std::pin::Pin::new(&mut writer).poll_write(&mut cx, &data),
                Poll::Ready(Ok(n)) if n == CHUNK_SIZE
            ));
            let encrypted = if mixed {
                assert!(matches!(
                    std::pin::Pin::new(&mut writer).poll_write(&mut cx, &data[CHUNK_SIZE..]),
                    Poll::Ready(Ok(1))
                ));
                Write::flush(&mut writer).unwrap();
                writer.finish().unwrap().into_inner()
            } else {
                futures::executor::block_on(writer.close()).unwrap();
                assert!(matches!(
                    std::pin::Pin::new(&mut writer).poll_write(&mut cx, b"unused"),
                    Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WriteZero
                ));
                writer.inner.into_inner()
            };
            let mut reader =
                Stream::decrypt_async(PayloadKey([7; 32].into()), encrypted.as_slice());
            let mut decoded = Vec::new();
            let mut first_chunk = vec![0; CHUNK_SIZE];
            assert!(matches!(
                std::pin::Pin::new(&mut reader).poll_read(&mut cx, &mut []),
                Poll::Ready(Ok(0))
            ));
            use futures::AsyncReadExt;
            futures::executor::block_on(AsyncReadExt::read_exact(&mut reader, &mut first_chunk))
                .unwrap();
            assert!(matches!(
                std::pin::Pin::new(&mut reader).poll_read(&mut cx, &mut []),
                Poll::Ready(Ok(0))
            ));
            futures::executor::block_on(AsyncReadExt::read_to_end(&mut reader, &mut decoded))
                .unwrap();
            first_chunk.extend(decoded);
            assert_eq!(first_chunk, data[..CHUNK_SIZE + usize::from(mixed)]);
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn pending_close_excludes_new_input_and_zero_writes_are_retryable() {
        use std::cell::Cell;
        use std::pin::Pin;
        use std::task::Context;

        struct Sink<'a> {
            mode: &'a Cell<u8>,
            bytes: &'a mut Vec<u8>,
        }
        impl AsyncWrite for Sink<'_> {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                match self.mode.get() {
                    0 => Poll::Pending,
                    1 => Poll::Ready(Ok(0)),
                    _ => Poll::Ready(self.get_mut().bytes.write(buf)),
                }
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let mode = Cell::new(0);
        let mut encrypted = Vec::new();
        let mut cx = noop_context();
        {
            let sink = Sink {
                mode: &mode,
                bytes: &mut encrypted,
            };
            let mut writer = Stream::encrypt_async(PayloadKey([7; 32].into()), sink);
            let mut writer = Pin::new(&mut writer);
            assert!(
                matches!(writer.as_mut().poll_write(&mut cx, &vec![42; CHUNK_SIZE]), Poll::Ready(Ok(n)) if n == CHUNK_SIZE)
            );
            assert!(matches!(
                writer.as_mut().poll_write(&mut cx, b"next"),
                Poll::Ready(Ok(4))
            ));
            assert!(
                writer
                    .as_mut()
                    .poll_write(&mut cx, b"cancelled")
                    .is_pending()
            );
            assert!(writer.as_mut().poll_close(&mut cx).is_pending());
            assert!(
                matches!(writer.as_mut().poll_write(&mut cx, b"rejected"), Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WriteZero)
            );
            mode.set(1);
            assert!(
                matches!(writer.as_mut().poll_close(&mut cx), Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WriteZero)
            );
            mode.set(2);
            assert!(matches!(
                writer.as_mut().poll_close(&mut cx),
                Poll::Ready(Ok(()))
            ));
        }
        let mut decoded = Vec::new();
        Stream::decrypt(PayloadKey([7; 32].into()), encrypted.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, [vec![42; CHUNK_SIZE], b"next".to_vec()].concat());
    }

    #[test]
    fn length_probe_rejects_a_changed_end_and_restores_position() {
        use std::cell::Cell;

        struct ChangingEnd<'a> {
            inner: Cursor<Vec<u8>>,
            end_offset: &'a Cell<i64>,
            bytes_read: usize,
        }

        impl Read for ChangingEnd<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.bytes_read += n;
                Ok(n)
            }
        }

        impl Seek for ChangingEnd<'_> {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                match pos {
                    SeekFrom::End(offset) => self
                        .inner
                        .seek(SeekFrom::End(offset + self.end_offset.get())),
                    _ => self.inner.seek(pos),
                }
            }

            fn stream_position(&mut self) -> io::Result<u64> {
                self.inner.stream_position()
            }
        }

        let data = vec![42; CHUNK_SIZE - 3];
        let mut writer = Stream::encrypt(PayloadKey([7; 32].into()), Vec::new());
        writer.write_all(&data).unwrap();
        let end_offset = Cell::new(0);
        let inner = ChangingEnd {
            inner: Cursor::new(writer.finish().unwrap()),
            end_offset: &end_offset,
            bytes_read: 0,
        };
        let mut reader = Stream::decrypt(PayloadKey([7; 32].into()), inner);
        for offset in [-1, 1] {
            end_offset.set(offset);
            reader.inner.bytes_read = 0;
            assert_eq!(
                reader.seek(SeekFrom::End(0)).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(reader.inner.stream_position().unwrap(), 0);
            assert!(reader.inner.bytes_read <= data.len() + TAG_SIZE);
            assert_eq!(reader.stream_position().unwrap(), 0);
        }
        end_offset.set(0);
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), data.len() as u64);
        reader.seek(SeekFrom::Start(0)).unwrap();
        let mut decoded = Vec::new();
        reader.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, data);
    }
}

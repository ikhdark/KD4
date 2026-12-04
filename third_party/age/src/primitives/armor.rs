//! I/O helper structs for the age ASCII armor format.

use base64::{Engine, prelude::BASE64_STANDARD};
use pin_project::pin_project;
use std::error;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use zeroize::Zeroizing;

use crate::util::LINE_ENDING;

#[cfg(feature = "async")]
use futures::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, BufReader as AsyncBufReader},
    ready,
    task::{Context, Poll},
};
#[cfg(feature = "async")]
use std::pin::Pin;

pub(crate) const ARMORED_COLUMNS_PER_LINE: usize = 64;
const ARMORED_BYTES_PER_LINE: usize = ARMORED_COLUMNS_PER_LINE / 4 * 3;
pub(crate) const ARMORED_BEGIN_MARKER: &str = "-----BEGIN AGE ENCRYPTED FILE-----";
pub(crate) const ARMORED_END_MARKER: &str = "-----END AGE ENCRYPTED FILE-----";

const MAX_ARMOR_LINE: usize = ARMORED_COLUMNS_PER_LINE + 2;
const BASE64_CHUNK_SIZE_COLUMNS: usize = 8 * 1024;
const BASE64_CHUNK_SIZE_BYTES: usize = BASE64_CHUNK_SIZE_COLUMNS / 4 * 3;

/// Specifies the format that [`ArmoredWriter`] should apply to its output.
pub enum Format {
    /// age binary format.
    Binary,
    /// ASCII armored format.
    AsciiArmor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Sync,
    #[cfg(feature = "async")]
    Async,
}

struct ArmorOutput {
    mode: OutputMode,
    bytes: Vec<u8>,
    pending: Vec<u8>,
    offset: usize,
    column: usize,
    #[cfg(feature = "async")]
    closing: bool,
    #[cfg(feature = "async")]
    footer_queued: bool,
    #[cfg(feature = "async")]
    closed: bool,
}

impl ArmorOutput {
    fn new(mode: OutputMode) -> Self {
        let mut pending = Vec::with_capacity(
            BASE64_CHUNK_SIZE_COLUMNS
                + (BASE64_CHUNK_SIZE_COLUMNS / ARMORED_COLUMNS_PER_LINE + 3) * LINE_ENDING.len()
                + ARMORED_END_MARKER.len(),
        );
        pending.extend_from_slice(ARMORED_BEGIN_MARKER.as_bytes());
        pending.extend_from_slice(LINE_ENDING.as_bytes());
        Self {
            mode,
            bytes: Vec::with_capacity(BASE64_CHUNK_SIZE_BYTES),
            pending,
            offset: 0,
            column: 0,
            #[cfg(feature = "async")]
            closing: false,
            #[cfg(feature = "async")]
            footer_queued: false,
            #[cfg(feature = "async")]
            closed: false,
        }
    }

    fn check_mode(&self, mode: OutputMode) -> io::Result<()> {
        if self.mode == mode {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "armor writer I/O mode mismatch",
            ))
        }
    }

    fn encoded_pending(&self) -> &[u8] {
        &self.pending[self.offset..]
    }

    fn advance(&mut self, n: usize) -> io::Result<()> {
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.offset += n;
        if self.offset == self.pending.len() {
            self.pending.clear();
            self.offset = 0;
        }
        Ok(())
    }

    fn encode(&mut self, last: bool) {
        debug_assert!(self.pending.is_empty());
        let count = if last {
            self.bytes.len()
        } else {
            self.bytes.len() / 3 * 3
        };
        let mut bytes = &self.bytes[..count];
        while !bytes.is_empty() {
            if self.column == ARMORED_COLUMNS_PER_LINE {
                self.pending.extend_from_slice(LINE_ENDING.as_bytes());
                self.column = 0;
            }
            let n = bytes
                .len()
                .min((ARMORED_COLUMNS_PER_LINE - self.column) / 4 * 3);
            let encoded_len = n.div_ceil(3) * 4;
            let offset = self.pending.len();
            self.pending.resize(offset + encoded_len, 0);
            BASE64_STANDARD
                .encode_slice(&bytes[..n], &mut self.pending[offset..])
                .expect("output has room for the Base64 encoding");
            self.column += encoded_len;
            bytes = &bytes[n..];
        }
        self.bytes.drain(..count);

        if last {
            self.pending.extend_from_slice(LINE_ENDING.as_bytes());
            self.pending
                .extend_from_slice(ARMORED_END_MARKER.as_bytes());
            self.pending.extend_from_slice(LINE_ENDING.as_bytes());
        }
    }

    fn accept(&mut self, buf: &[u8]) -> usize {
        let n = (BASE64_CHUNK_SIZE_BYTES - self.bytes.len()).min(buf.len());
        self.bytes.extend_from_slice(&buf[..n]);
        n
    }

    fn flush_pending(&mut self, mut inner: impl Write) -> io::Result<()> {
        while !self.encoded_pending().is_empty() {
            match inner.write(self.encoded_pending()) {
                Ok(n) => self.advance(n)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(feature = "async")]
    fn poll_flush_pending<W: AsyncWrite>(
        &mut self,
        mut inner: Pin<&mut W>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        while !self.encoded_pending().is_empty() {
            let n = ready!(inner.as_mut().poll_write(cx, self.encoded_pending()))?;
            self.advance(n)?;
        }
        Poll::Ready(Ok(()))
    }
}

/// Writer that optionally applies the age ASCII armor format.
///
/// # Examples
///
/// ```
/// # use std::io::Read;
/// use std::io::Write;
/// use std::iter;
///
/// # fn run_main() -> Result<(), ()> {
/// # let identity = age::pq::Identity::generate();
/// # let load_recipient = || Ok(identity.to_public());
/// let recipient = load_recipient()?;
/// let plaintext = b"Hello world!";
///
/// # fn encrypt(recipient: age::pq::Recipient, plaintext: &[u8]) -> Result<Vec<u8>, age::EncryptError> {
/// let encrypted = {
///     let encryptor = age::Encryptor::with_recipients(iter::once(&recipient as _))
///         .expect("we provided a recipient");
///
///     let mut encrypted = vec![];
///     let mut writer = encryptor.wrap_output(
///         age::armor::ArmoredWriter::wrap_output(
///             &mut encrypted,
///             age::armor::Format::AsciiArmor,
///         )?
///     )?;
///     writer.write_all(plaintext)?;
///     writer.finish()
///         .and_then(|armor| armor.finish())?;
///
///     encrypted
/// };
/// # Ok(encrypted)
/// # }
/// # fn decrypt(identity: age::pq::Identity, encrypted: Vec<u8>) -> Result<Vec<u8>, age::DecryptError> {
/// # let decrypted = {
/// #     let decryptor = age::Decryptor::new(age::armor::ArmoredReader::new(&encrypted[..]))?;
/// #     let mut decrypted = vec![];
/// #     let mut reader = decryptor.decrypt(iter::once(&identity as &dyn age::Identity))?;
/// #     reader.read_to_end(&mut decrypted)?;
/// #     decrypted
/// # };
/// # Ok(decrypted)
/// # }
/// # let decrypted = decrypt(
/// #     identity,
/// #     encrypt(recipient, &plaintext[..]).map_err(|_| ())?
/// # ).map_err(|_| ())?;
/// # assert_eq!(decrypted, plaintext);
/// # Ok(())
/// # }
/// # run_main().unwrap();
/// ```
#[pin_project]
pub struct ArmoredWriter<W> {
    #[pin]
    inner: W,
    armor: Option<ArmorOutput>,
}

impl<W: Write> ArmoredWriter<W> {
    /// Wraps the given output in an `ArmoredWriter` that will apply the given [`Format`].
    ///
    /// When ASCII armoring is enabled, use only the synchronous I/O methods.
    pub fn wrap_output(mut output: W, format: Format) -> io::Result<Self> {
        let armor = match format {
            Format::AsciiArmor => {
                let mut armor = ArmorOutput::new(OutputMode::Sync);
                armor.flush_pending(&mut output)?;
                Some(armor)
            }
            Format::Binary => None,
        };
        Ok(Self {
            inner: output,
            armor,
        })
    }

    /// Writes the end marker of the age file, if armoring was enabled.
    ///
    /// You **MUST** call `finish` when you are done writing, in order to finish the
    /// armoring process. Failing to call `finish` will result in a truncated file that
    /// will fail to decrypt.
    pub fn finish(mut self) -> io::Result<W> {
        if let Some(armor) = &mut self.armor {
            armor.check_mode(OutputMode::Sync)?;
            armor.flush_pending(&mut self.inner)?;
            armor.encode(true);
            armor.flush_pending(&mut self.inner)?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for ArmoredWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(armor) = &mut self.armor else {
            return self.inner.write(buf);
        };
        armor.check_mode(OutputMode::Sync)?;
        if buf.is_empty() {
            return Ok(0);
        }
        armor.flush_pending(&mut self.inner)?;
        if armor.bytes.len() == BASE64_CHUNK_SIZE_BYTES {
            armor.encode(false);
            armor.flush_pending(&mut self.inner)?;
        }
        Ok(armor.accept(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(armor) = &mut self.armor {
            armor.check_mode(OutputMode::Sync)?;
            armor.flush_pending(&mut self.inner)?;
            armor.encode(false);
            armor.flush_pending(&mut self.inner)?;
        }
        self.inner.flush()
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<W: AsyncWrite> ArmoredWriter<W> {
    /// Wraps the given output in an `ArmoredWriter` that will apply the given [`Format`].
    ///
    /// When ASCII armoring is enabled, use only the asynchronous I/O methods.
    pub fn wrap_async_output(output: W, format: Format) -> Self {
        let armor = match format {
            Format::AsciiArmor => Some(ArmorOutput::new(OutputMode::Async)),
            Format::Binary => None,
        };
        Self {
            inner: output,
            armor,
        }
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<W: AsyncWrite> AsyncWrite for ArmoredWriter<W> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut this = self.project();
        let Some(armor) = this.armor else {
            return this.inner.poll_write(cx, buf);
        };
        armor.check_mode(OutputMode::Async)?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if armor.closing {
            return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
        }
        ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
        if armor.bytes.len() == BASE64_CHUNK_SIZE_BYTES {
            armor.encode(false);
            ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
        }
        Poll::Ready(Ok(armor.accept(buf)))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let mut this = self.project();
        if let Some(armor) = this.armor {
            armor.check_mode(OutputMode::Async)?;
            ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
            if !armor.closing {
                armor.encode(false);
                ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
            }
        }
        this.inner.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut this = self.project();
        let Some(armor) = this.armor else {
            return this.inner.poll_close(cx);
        };
        armor.check_mode(OutputMode::Async)?;
        if armor.closed {
            return Poll::Ready(Ok(()));
        }
        armor.closing = true;
        ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
        if !armor.footer_queued {
            armor.encode(true);
            armor.footer_queued = true;
            ready!(armor.poll_flush_pending(this.inner.as_mut(), cx))?;
        }
        ready!(this.inner.poll_close(cx))?;
        armor.closed = true;
        Poll::Ready(Ok(()))
    }
}

/// The various errors that can be returned while parsing the armored format.
#[derive(Debug)]
#[non_exhaustive]
pub enum ArmoredReadError {
    /// An error occurred while parsing Base64.
    Base64(base64::DecodeSliceError),
    /// The begin marker for the armor is invalid.
    InvalidBeginMarker,
    /// Invalid UTF-8 characters were encountered between the begin and end marker.
    InvalidUtf8,
    /// A line of the armor contains a `\r` character.
    LineContainsCr,
    /// The final Base64 line is non-canonical.
    MissingPadding,
    /// The armor is not wrapped at 64 characters.
    NotWrappedAt64Chars,
    /// There is a short line in the middle of the armor (only the final line may be short).
    ShortLineInMiddle,
    /// There are trailing non-whitespace characters after the end marker.
    TrailingGarbage,
}

impl fmt::Display for ArmoredReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArmoredReadError::Base64(e) => e.fmt(f),
            ArmoredReadError::InvalidBeginMarker => write!(f, "invalid armor begin marker"),
            ArmoredReadError::InvalidUtf8 => write!(f, "stream did not contain valid UTF-8"),
            ArmoredReadError::LineContainsCr => write!(f, "line contains CR"),
            ArmoredReadError::MissingPadding => {
                write!(f, "invalid armor (last line is missing padding)")
            }
            ArmoredReadError::NotWrappedAt64Chars => {
                write!(f, "invalid armor (not wrapped at 64 characters)")
            }
            ArmoredReadError::ShortLineInMiddle => {
                write!(f, "invalid armor (short line in middle of encoding)")
            }
            ArmoredReadError::TrailingGarbage => {
                write!(
                    f,
                    "invalid armor (non-whitespace characters after end marker)"
                )
            }
        }
    }
}

impl error::Error for ArmoredReadError {}

/// The position in the underlying reader corresponding to the start of the data inside
/// the armor.
///
/// To impl Seek for ArmoredReader, we need to know the point in the reader corresponding
/// to the first byte of the armored data. But we can't query the reader for its current
/// position without having a specific constructor for `R: Read + Seek`, which makes the
/// higher-level API more complex. Instead, we count the number of bytes that have been
/// read from the reader:
/// - If armor is enabled, we count starting from after the first line (which is the armor
///   begin marker).
/// - If armor is disabled, we count from the first byte we read.
///
/// Then when we first need to seek, inside `impl Seek` we can query the reader's current
/// position and figure out where the start was.
#[derive(Debug)]
enum StartPos {
    /// An offset that we can subtract from the current position.
    Implicit(u64),
    /// The precise start position.
    Explicit(u64),
}

/// Reader that will parse the age ASCII armor format if detected.
///
/// # Examples
///
/// ```
/// use std::io::Read;
/// # use std::io::Write;
/// use std::iter;
///
/// # fn run_main() -> Result<(), ()> {
/// # fn encrypt(recipient: age::pq::Recipient, plaintext: &[u8]) -> Result<Vec<u8>, age::EncryptError> {
/// # let encrypted = {
/// #     let encryptor = age::Encryptor::with_recipients(iter::once(&recipient as _))
/// #         .expect("we provided a recipient");
/// #     let mut encrypted = vec![];
/// #     let mut writer = encryptor.wrap_output(
/// #         age::armor::ArmoredWriter::wrap_output(
/// #             &mut encrypted,
/// #             age::armor::Format::AsciiArmor,
/// #         )?
/// #     )?;
/// #     writer.write_all(plaintext)?;
/// #     writer.finish()
/// #         .and_then(|armor| armor.finish())?;
/// #     encrypted
/// # };
/// # Ok(encrypted)
/// # }
/// # let load_identity = || Ok(age::pq::Identity::generate());
/// let identity = load_identity()?;
/// # let plaintext = b"Hello world!";
/// # let load_encrypted_file = || encrypt(identity.to_public(), &plaintext[..]).map_err(|_| ());
/// let encrypted = load_encrypted_file()?;
///
/// # fn decrypt(identity: age::pq::Identity, encrypted: Vec<u8>) -> Result<Vec<u8>, age::DecryptError> {
/// let decrypted = {
///     let decryptor = age::Decryptor::new(age::armor::ArmoredReader::new(&encrypted[..]))?;
///
///     let mut decrypted = vec![];
///     let mut reader = decryptor.decrypt(iter::once(&identity as &dyn age::Identity))?;
///     reader.read_to_end(&mut decrypted)?;
///
///     decrypted
/// };
/// # Ok(decrypted)
/// # }
/// # let decrypted = decrypt(identity, encrypted).map_err(|_| ())?;
/// # assert_eq!(decrypted, plaintext);
/// # Ok(())
/// # }
/// # run_main().unwrap();
/// ```
#[pin_project]
pub struct ArmoredReader<R> {
    #[pin]
    inner: R,
    input: ArmorInput,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputStage {
    Detect,
    Binary,
    Body,
    Trailer,
    Done,
}

struct ArmorInput {
    start: StartPos,
    stage: InputStage,
    line: Zeroizing<Vec<u8>>,
    bytes: Zeroizing<[u8; ARMORED_BYTES_PER_LINE]>,
    begin: usize,
    end: usize,
    final_line: bool,
    failed: bool,
    data_len: Option<u64>,
    position: u64,
}

impl<R: Read> ArmoredReader<BufReader<R>> {
    /// Wraps a reader that may contain an armored age file.
    pub fn new(reader: R) -> Self {
        ArmoredReader::with_buffered(BufReader::new(reader))
    }
}

#[cfg(feature = "cli-common")]
impl<R: BufRead> ArmoredReader<R> {
    /// Wraps a buffered reader that may contain an armored age file.
    pub(crate) fn new_buffered(reader: R) -> Self {
        ArmoredReader::with_buffered(reader)
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<R: AsyncRead + Unpin> ArmoredReader<AsyncBufReader<R>> {
    /// Wraps a reader that may contain an armored age file.
    pub fn from_async_reader(inner: R) -> Self {
        ArmoredReader::with_buffered(AsyncBufReader::new(inner))
    }
}

impl<R> ArmoredReader<R> {
    fn with_buffered(inner: R) -> Self {
        Self {
            inner,
            input: ArmorInput::new(),
        }
    }
}

fn invalid_position() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid armor seek position")
}

fn armor_error(error: ArmoredReadError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

impl ArmorInput {
    fn new() -> Self {
        Self {
            start: StartPos::Implicit(0),
            stage: InputStage::Detect,
            line: Zeroizing::new(Vec::with_capacity(MAX_ARMOR_LINE)),
            bytes: Zeroizing::new([0; ARMORED_BYTES_PER_LINE]),
            begin: 0,
            end: 0,
            final_line: false,
            failed: false,
            data_len: None,
            position: 0,
        }
    }

    fn available(&self) -> &[u8] {
        self.limit_position(&self.bytes[self.begin..self.end])
    }

    fn binary_passthrough(&self) -> bool {
        self.stage == InputStage::Binary && self.begin == self.end
    }

    fn limit_position<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[..(bytes.len() as u64).min(u64::MAX - self.position) as usize]
    }

    fn count_reader_bytes(&mut self, read: usize) -> io::Result<()> {
        if let StartPos::Implicit(offset) = &mut self.start {
            *offset = offset
                .checked_add(read as u64)
                .ok_or_else(invalid_position)?;
        }
        Ok(())
    }

    fn need_input(&self) -> io::Result<bool> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "armor parser cannot continue after an invalid line or trailer",
            ));
        }
        Ok(match self.stage {
            InputStage::Detect | InputStage::Trailer => true,
            InputStage::Body => self.begin == self.end,
            InputStage::Binary | InputStage::Done => false,
        })
    }

    fn feed(&mut self, available: &[u8]) -> io::Result<usize> {
        let result = match self.stage {
            InputStage::Detect => self.detect(available),
            InputStage::Body => self.read_line(available),
            InputStage::Trailer => {
                if available.is_empty() {
                    self.stage = InputStage::Done;
                    Ok(0)
                } else if available.iter().all(u8::is_ascii_whitespace) {
                    self.count_reader_bytes(available.len())
                        .map(|_| available.len())
                } else {
                    Err(armor_error(ArmoredReadError::TrailingGarbage))
                }
            }
            _ => unreachable!("feed called without a pending input stage"),
        };
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn detect(&mut self, available: &[u8]) -> io::Result<usize> {
        let marker = ARMORED_BEGIN_MARKER.as_bytes();
        if self.end < marker.len() {
            if available.is_empty() {
                // Preserve every byte of a short binary input.
                self.stage = InputStage::Binary;
                return Ok(0);
            }
            let n = (marker.len() - self.end).min(available.len());
            self.count_reader_bytes(n)?;
            self.bytes[self.end..self.end + n].copy_from_slice(&available[..n]);
            self.end += n;
            if self.end == marker.len() && &self.bytes[..self.end] != marker {
                self.stage = InputStage::Binary;
            }
            return Ok(n);
        }

        match (self.end - marker.len(), available.first()) {
            (0, Some(b'\r')) => {
                self.end += 1;
                Ok(1)
            }
            (0 | 1, Some(b'\n')) => {
                // The physical origin of armored data is immediately after the begin line.
                self.start = StartPos::Implicit(0);
                self.end = 0;
                self.stage = InputStage::Body;
                Ok(1)
            }
            _ => Err(armor_error(ArmoredReadError::InvalidBeginMarker)),
        }
    }

    fn read_line(&mut self, available: &[u8]) -> io::Result<usize> {
        let scan = &available[..available.len().min(MAX_ARMOR_LINE - self.line.len())];
        let newline = scan.iter().position(|&b| b == b'\n');
        let n = newline.map_or(scan.len(), |index| index + 1);
        self.line.extend_from_slice(&scan[..n]);

        if newline.is_some() || available.is_empty() {
            self.parse_line()?;
        } else if self.line.len() == MAX_ARMOR_LINE {
            return Err(armor_error(ArmoredReadError::NotWrappedAt64Chars));
        }
        self.count_reader_bytes(n)?;
        Ok(n)
    }

    fn parse_line(&mut self) -> io::Result<()> {
        let line = std::str::from_utf8(&self.line)
            .map_err(|_| armor_error(ArmoredReadError::InvalidUtf8))?;
        let line = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        if line.contains('\r') {
            return Err(armor_error(ArmoredReadError::LineContainsCr));
        }
        if line == ARMORED_END_MARKER {
            self.stage = InputStage::Trailer;
            self.line.clear();
            return Ok(());
        }
        if self.final_line {
            return Err(armor_error(ArmoredReadError::ShortLineInMiddle));
        }
        if line.len() % 4 != 0 {
            return Err(armor_error(ArmoredReadError::MissingPadding));
        }
        if line.is_empty() || line.len() > ARMORED_COLUMNS_PER_LINE {
            return Err(armor_error(ArmoredReadError::NotWrappedAt64Chars));
        }

        // Publish the new buffer only after decoding succeeds.
        let decoded = BASE64_STANDARD
            .decode_slice(line.as_bytes(), self.bytes.as_mut())
            .map_err(|e| armor_error(ArmoredReadError::Base64(e)))?;
        self.final_line = decoded < ARMORED_BYTES_PER_LINE;
        self.begin = 0;
        self.end = decoded;
        self.line.clear();
        Ok(())
    }

    fn consume(&mut self, amt: usize) {
        if !self.binary_passthrough() {
            assert!(amt <= self.end - self.begin);
            self.begin += amt;
        }
        self.position = self
            .position
            .checked_add(amt as u64)
            .expect("consume amount exceeded the bytes returned by fill_buf");
    }
}

impl<R: BufRead> BufRead for ArmoredReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.input.need_input()? {
            let n = self.input.feed(self.inner.fill_buf()?)?;
            self.inner.consume(n);
        }
        if self.input.binary_passthrough() {
            Ok(self.input.limit_position(self.inner.fill_buf()?))
        } else {
            Ok(self.input.available())
        }
    }

    fn consume(&mut self, amt: usize) {
        if self.input.binary_passthrough() {
            self.input
                .count_reader_bytes(amt)
                .expect("consume amount exceeded the input position range");
            self.inner.consume(amt);
        }
        self.input.consume(amt);
    }
}

impl<R: BufRead> Read for ArmoredReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // Return already-buffered bytes before attempting another fallible read.
        let read = self.fill_buf()?.read(buf)?;
        self.consume(read);
        Ok(read)
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<R: AsyncBufRead + Unpin> AsyncBufRead for ArmoredReader<R> {
    fn poll_fill_buf(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<&[u8]>> {
        let this = self.get_mut();
        while this.input.need_input()? {
            let n = this
                .input
                .feed(ready!(Pin::new(&mut this.inner).poll_fill_buf(cx))?)?;
            Pin::new(&mut this.inner).consume(n);
        }
        if this.input.binary_passthrough() {
            let buf = ready!(Pin::new(&mut this.inner).poll_fill_buf(cx))?;
            Poll::Ready(Ok(this.input.limit_position(buf)))
        } else {
            Poll::Ready(Ok(this.input.available()))
        }
    }

    fn consume(self: Pin<&mut Self>, amt: usize) {
        let this = self.get_mut();
        if this.input.binary_passthrough() {
            this.input
                .count_reader_bytes(amt)
                .expect("consume amount exceeded the input position range");
            Pin::new(&mut this.inner).consume(amt);
        }
        this.input.consume(amt);
    }
}

#[cfg(feature = "async")]
#[cfg_attr(docsrs, doc(cfg(feature = "async")))]
impl<R: AsyncBufRead + Unpin> AsyncRead for ArmoredReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let read = ready!(self.as_mut().poll_fill_buf(cx))?.read(buf)?;
        self.consume(read);
        Poll::Ready(Ok(read))
    }
}

impl<R: BufRead + Seek> ArmoredReader<R> {
    fn start(&mut self) -> io::Result<u64> {
        match self.input.start {
            StartPos::Implicit(offset) => {
                let start = self
                    .inner
                    .stream_position()?
                    .checked_sub(offset)
                    .ok_or_else(invalid_position)?;
                self.input.start = StartPos::Explicit(start);
                Ok(start)
            }
            StartPos::Explicit(start) => Ok(start),
        }
    }

    fn reset_body(&mut self, start: u64) -> io::Result<()> {
        self.inner.seek(SeekFrom::Start(start))?;
        self.input.line.clear();
        self.input.begin = 0;
        self.input.end = 0;
        self.input.final_line = false;
        self.input.failed = false;
        self.input.stage = InputStage::Body;
        self.input.position = 0;
        Ok(())
    }

    fn seek_body(&mut self, start: u64, target: u64) -> io::Result<u64> {
        if !self.input.failed
            && self.input.stage == InputStage::Body
            && target < self.input.position
        {
            let back = self.input.position - target;
            if back <= self.input.begin as u64 {
                self.input.begin -= back as usize;
                self.input.position = target;
                return Ok(target);
            }
        }
        if self.input.failed || target < self.input.position {
            self.reset_body(start)?;
        }
        while self.input.position < target {
            let n = (self.fill_buf()?.len() as u64).min(target - self.input.position) as usize;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.consume(n);
        }
        Ok(target)
    }
}

impl<R: BufRead + Seek> Seek for ArmoredReader<R> {
    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.input.position)
    }

    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if pos == SeekFrom::Current(0) {
            return self.stream_position();
        }
        while self.input.stage == InputStage::Detect && self.input.need_input()? {
            let n = self.input.feed(self.inner.fill_buf()?)?;
            self.inner.consume(n);
        }
        let start = self.start()?;
        let binary = self.input.stage == InputStage::Binary;
        let target = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(offset) => self
                .input
                .position
                .checked_add_signed(offset)
                .ok_or_else(invalid_position)?,
            SeekFrom::End(offset) if binary => {
                let physical = self.inner.stream_position()?;
                let measured = self.inner.seek(SeekFrom::End(0));
                self.inner.seek(SeekFrom::Start(physical))?;
                measured?
                    .checked_sub(start)
                    .and_then(|len| len.checked_add_signed(offset))
                    .ok_or_else(invalid_position)?
            }
            SeekFrom::End(offset) => {
                let len = if let Some(len) = self.input.data_len {
                    len
                } else {
                    let original = self.input.position;
                    loop {
                        let n = self.fill_buf()?.len();
                        if n == 0 {
                            break;
                        }
                        self.consume(n);
                    }
                    let len = self.input.position;
                    self.input.data_len = Some(len);
                    if len.checked_add_signed(offset).is_none() {
                        self.seek_body(start, original)?;
                        return Err(invalid_position());
                    }
                    len
                };
                len.checked_add_signed(offset)
                    .ok_or_else(invalid_position)?
            }
        };

        if binary {
            let physical = start.checked_add(target).ok_or_else(invalid_position)?;
            self.inner.seek(SeekFrom::Start(physical))?;
            self.input.begin = 0;
            self.input.end = 0;
            self.input.position = target;
            Ok(target)
        } else {
            self.seek_body(start, target)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Seek, SeekFrom, Write};

    use super::{ARMORED_BYTES_PER_LINE, ArmoredReader, ArmoredWriter, Format};

    #[cfg(feature = "async")]
    use futures::{
        io::{AsyncRead, AsyncWrite},
        pin_mut,
        task::Poll,
    };
    #[cfg(feature = "async")]
    use futures_test::task::noop_context;

    struct FailsAfterLine<R> {
        inner: R,
        fail_at: u64,
    }

    impl<R: std::io::BufRead + Seek> Read for FailsAfterLine<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.inner.stream_position()? >= self.fail_at {
                Err(std::io::Error::other("temporary input failure"))
            } else {
                let remaining = (self.fail_at - self.inner.stream_position()?) as usize;
                let len = remaining.min(buf.len());
                self.inner.read(&mut buf[..len])
            }
        }
    }

    impl<R: std::io::BufRead + Seek> std::io::BufRead for FailsAfterLine<R> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.inner.stream_position()? >= self.fail_at {
                Err(std::io::Error::other("temporary input failure"))
            } else {
                self.inner.fill_buf()
            }
        }

        fn consume(&mut self, amount: usize) {
            self.inner.consume(amount);
        }
    }

    #[test]
    fn returns_decoded_bytes_before_next_line_failure() {
        let data = vec![42; 48];
        let mut writer = ArmoredWriter::wrap_output(Vec::new(), Format::AsciiArmor).unwrap();
        writer.write_all(&data).unwrap();
        let armored = writer.finish().unwrap();
        let first_line_end = armored.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        let second_line_end = armored[first_line_end..]
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap()
            + first_line_end
            + 1;
        let input = || FailsAfterLine {
            inner: Cursor::new(armored.as_slice()),
            fail_at: second_line_end as u64,
        };

        fn check_reads(data: &[u8], mut read: impl FnMut(&mut [u8]) -> std::io::Result<usize>) {
            let mut first = [0; 1];
            assert_eq!(read(&mut first).unwrap(), 1);
            assert_eq!(first, data[..1]);
            let mut output = [0; 192];
            let n = read(&mut output).unwrap();
            assert_eq!(&output[..n], &data[1..]);
            assert_eq!(read(&mut []).unwrap(), 0);
            assert_eq!(
                read(&mut output).unwrap_err().kind(),
                std::io::ErrorKind::Other
            );
        }

        let mut reader = ArmoredReader::new(input());
        check_reads(&data, |buf| reader.read(buf));

        #[cfg(feature = "async")]
        {
            use futures::io::{AllowStdIo, AsyncReadExt};
            let mut reader = ArmoredReader::from_async_reader(AllowStdIo::new(input()));
            check_reads(&data, |buf| futures::executor::block_on(reader.read(buf)));
        }
    }

    #[test]
    fn armored_flush_round_trip() {
        let data = vec![0x42; 20_000];
        let mut expected = ArmoredWriter::wrap_output(Vec::new(), Format::AsciiArmor).unwrap();
        expected.write_all(&data).unwrap();
        let expected = expected.finish().unwrap();

        let mut writer = ArmoredWriter::wrap_output(Vec::new(), Format::AsciiArmor).unwrap();
        writer.write_all(&data[..10_000]).unwrap();
        writer.flush().unwrap();
        writer.flush().unwrap();
        writer.write_all(&data[10_000..]).unwrap();
        let armored = writer.finish().unwrap();

        assert_eq!(armored, expected, "flushing changed the armored output");
        let mut decoded = vec![];
        ArmoredReader::new(&armored[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, data);
    }

    #[cfg(feature = "async")]
    #[test]
    fn armored_async_flush_round_trip() {
        let data = vec![0x42; 3_000];
        let mut expected = ArmoredWriter::wrap_output(Vec::new(), Format::AsciiArmor).unwrap();
        expected.write_all(&data).unwrap();
        let expected = expected.finish().unwrap();

        let mut armored = vec![];
        {
            let writer = ArmoredWriter::wrap_async_output(&mut armored, Format::AsciiArmor);
            pin_mut!(writer);
            let mut cx = noop_context();

            for part in [&data[..1_500], &data[1_500..]] {
                let mut remaining = part;
                while !remaining.is_empty() {
                    match writer.as_mut().poll_write(&mut cx, remaining) {
                        Poll::Ready(Ok(written)) if written > 0 => {
                            remaining = &remaining[written..]
                        }
                        other => panic!("Unexpected write result: {other:?}"),
                    }
                }
                match writer.as_mut().poll_flush(&mut cx) {
                    Poll::Ready(Ok(())) => (),
                    other => panic!("Unexpected flush result: {other:?}"),
                }
            }
            match writer.as_mut().poll_close(&mut cx) {
                Poll::Ready(Ok(())) => (),
                other => panic!("Unexpected close result: {other:?}"),
            }
        }

        assert_eq!(armored, expected, "flushing changed the armored output");
        let mut decoded = vec![];
        ArmoredReader::new(&armored[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn armored_round_trip() {
        const MAX_LEN: usize = ARMORED_BYTES_PER_LINE * 50;

        let mut data = Vec::with_capacity(MAX_LEN);

        for i in 0..MAX_LEN {
            data.push(i as u8);

            let mut encoded = vec![];
            {
                let mut out = ArmoredWriter::wrap_output(&mut encoded, Format::AsciiArmor).unwrap();
                out.write_all(&data).unwrap();
                out.finish().unwrap();
            }

            let mut buf = vec![];
            {
                let mut input = ArmoredReader::new(&encoded[..]);
                input.read_to_end(&mut buf).unwrap();
            }

            assert_eq!(buf, data);
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn armored_async_round_trip() {
        const MAX_LEN: usize = ARMORED_BYTES_PER_LINE * 50;

        let mut data = Vec::with_capacity(MAX_LEN);

        for i in 0..MAX_LEN {
            data.push(i as u8);

            let mut encoded = vec![];
            {
                let w = ArmoredWriter::wrap_async_output(&mut encoded, Format::AsciiArmor);
                pin_mut!(w);

                let mut cx = noop_context();

                let mut tmp = &data[..];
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
            }

            let mut buf = vec![];
            {
                let input = ArmoredReader::from_async_reader(&encoded[..]);
                pin_mut!(input);

                let mut cx = noop_context();

                let mut tmp = [0; 4096];
                loop {
                    match input.as_mut().poll_read(&mut cx, &mut tmp) {
                        Poll::Ready(Ok(0)) => break,
                        Poll::Ready(Ok(read)) => buf.extend_from_slice(&tmp[..read]),
                        Poll::Ready(Err(e)) => panic!("Unexpected error: {e}"),
                        Poll::Pending => panic!("Unexpected Pending"),
                    }
                }
            }

            assert_eq!(buf, data);
        }
    }

    #[test]
    fn binary_seeking() {
        let mut data = vec![0; 100 * 100];
        for (i, b) in data.iter_mut().enumerate() {
            *b = i as u8;
        }

        let mut written = vec![];
        {
            let mut w = ArmoredWriter::wrap_output(&mut written, Format::Binary).unwrap();
            w.write_all(&data).unwrap();
            w.finish().unwrap();
        };
        assert_eq!(written, data);

        let mut r = ArmoredReader::new(Cursor::new(written));

        // Read part-way into the first "line"
        let mut buf = vec![0; 100];
        r.read_exact(&mut buf[..5]).unwrap();
        assert_eq!(&buf[..5], &data[..5]);

        // Seek back to the beginning
        r.seek(SeekFrom::Start(0)).unwrap();

        // Read into the middle of the data
        for i in 0..70 {
            r.read_exact(&mut buf).unwrap();
            assert_eq!(&buf[..], &data[100 * i..100 * (i + 1)]);
        }

        // Seek back into the first line
        r.seek(SeekFrom::Start(5)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[5..105]);

        // Seek forwards from the current position
        r.seek(SeekFrom::Current(500)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[605..705]);

        // Seek backwards from the end
        r.seek(SeekFrom::End(-1337)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[data.len() - 1337..data.len() - 1237]);
    }

    #[test]
    fn armored_seeking() {
        let mut data = vec![0; 100 * 100];
        for (i, b) in data.iter_mut().enumerate() {
            *b = i as u8;
        }

        let mut armored = vec![];
        {
            let mut w = ArmoredWriter::wrap_output(&mut armored, Format::AsciiArmor).unwrap();
            w.write_all(&data).unwrap();
            w.finish().unwrap();
        };

        let mut r = ArmoredReader::new(Cursor::new(armored));

        // Read part-way into the first "line"
        let mut buf = vec![0; 100];
        r.read_exact(&mut buf[..5]).unwrap();
        assert_eq!(&buf[..5], &data[..5]);

        // Seek back to the beginning
        r.seek(SeekFrom::Start(0)).unwrap();

        // Read into the middle of the data
        for i in 0..70 {
            r.read_exact(&mut buf).unwrap();
            assert_eq!(&buf[..], &data[100 * i..100 * (i + 1)]);
        }

        // Seek back into the first line
        r.seek(SeekFrom::Start(5)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[5..105]);

        // Seek forwards from the current position
        r.seek(SeekFrom::Current(500)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[605..705]);

        // Seek backwards from the end
        r.seek(SeekFrom::End(-1337)).unwrap();
        r.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &data[data.len() - 1337..data.len() - 1237]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn armored_async_cross_check() {
        let data =
            vec![42; (super::BASE64_CHUNK_SIZE_BYTES * 2) + (super::ARMORED_BYTES_PER_LINE * 10)];

        let mut encoded_sync = vec![];
        {
            let mut out =
                ArmoredWriter::wrap_output(&mut encoded_sync, Format::AsciiArmor).unwrap();
            out.write_all(&data).unwrap();
            out.finish().unwrap();
        }

        let mut encoded_async = vec![];
        {
            let w = ArmoredWriter::wrap_async_output(&mut encoded_async, Format::AsciiArmor);
            pin_mut!(w);

            let mut cx = noop_context();

            let mut tmp = &data[..];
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
        }

        assert_eq!(encoded_sync, encoded_async);

        let mut buf_sync = vec![];
        {
            let mut input = ArmoredReader::new(&encoded_sync[..]);
            input.read_to_end(&mut buf_sync).unwrap();
        }

        let mut buf_async = vec![];
        {
            let input = ArmoredReader::from_async_reader(&encoded_async[..]);
            pin_mut!(input);

            let mut cx = noop_context();

            let mut tmp = [0; 4096];
            loop {
                match input.as_mut().poll_read(&mut cx, &mut tmp) {
                    Poll::Ready(Ok(0)) => break,
                    Poll::Ready(Ok(read)) => buf_async.extend_from_slice(&tmp[..read]),
                    Poll::Ready(Err(e)) => panic!("Unexpected error: {e}"),
                    Poll::Pending => panic!("Unexpected Pending"),
                }
            }
        }

        assert_eq!(buf_async, data);
        assert_eq!(buf_sync, data);
    }

    #[test]
    fn flush_delivers_complete_quanta_and_retries_from_the_written_offset() {
        use std::io;

        struct Sink {
            bytes: Vec<u8>,
            fail_at: Option<usize>,
        }

        impl Write for Sink {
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

        let chunk = super::BASE64_CHUNK_SIZE_BYTES;
        let data = vec![42; chunk + 7];
        let mut writer = ArmoredWriter::wrap_output(
            Sink {
                bytes: Vec::new(),
                fail_at: None,
            },
            Format::AsciiArmor,
        )
        .unwrap();
        let marker_end = writer.inner.bytes.len();
        writer.inner.fail_at = Some(marker_end + 17);
        writer.write_all(&data[..chunk]).unwrap();
        assert_eq!(
            writer.write(&data[chunk..]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.flush().unwrap();
        assert!(writer.inner.bytes.len() >= marker_end + chunk / 3 * 4);
        writer.write_all(&data[chunk..]).unwrap();
        writer.flush().unwrap();
        let armored = writer.finish().unwrap().bytes;
        let mut decoded = Vec::new();
        ArmoredReader::new(armored.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn retry_fragmented_detection_and_line_then_rewind_after_trailer() {
        use std::io;

        struct Reader {
            inner: Cursor<Vec<u8>>,
            fail_at: Vec<u64>,
        }

        impl Read for Reader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if let Some(at) = self.fail_at.first().copied() {
                    let pos = self.inner.position();
                    if pos == at {
                        self.fail_at.remove(0);
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    let n = buf.len().min((at - pos) as usize);
                    return self.inner.read(&mut buf[..n]);
                }
                self.inner.read(buf)
            }
        }

        impl Seek for Reader {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.inner.seek(pos)
            }

            fn stream_position(&mut self) -> io::Result<u64> {
                self.inner.stream_position()
            }
        }

        let data = vec![42; 47];
        let mut writer =
            ArmoredWriter::wrap_output(b"prefix".to_vec(), Format::AsciiArmor).unwrap();
        writer.write_all(&data).unwrap();
        let mut armored = writer.finish().unwrap();
        armored.extend_from_slice(b" \r\n\t");
        let mut cursor = Cursor::new(armored);
        cursor.set_position(6);
        let mut reader = ArmoredReader::new(Reader {
            inner: cursor,
            fail_at: vec![12, 60],
        });
        let mut decoded = Vec::new();
        for _ in 0..2 {
            assert_eq!(
                reader.read_to_end(&mut decoded).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        reader.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, data);
        assert_eq!(reader.stream_position().unwrap(), data.len() as u64);
        reader.seek(SeekFrom::Start(0)).unwrap();
        decoded.clear();
        reader.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn binary_bulk_reads_and_end_seek_from_past_eof() {
        let data = vec![42; 1024];
        let mut reader = ArmoredReader::new(Cursor::new(data));
        let mut buf = [0; 256];
        assert!(reader.read(&mut buf).unwrap() > 0);
        assert_eq!(reader.read(&mut buf).unwrap(), buf.len());
        assert_eq!(reader.seek(SeekFrom::Start(u64::MAX)).unwrap(), u64::MAX);
        assert_eq!(
            reader.seek(SeekFrom::Current(1)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(reader.seek(SeekFrom::End(0)).unwrap(), 1024);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_fragmented_input_reaches_real_eof_and_output_makes_boundary_progress() {
        use futures::io::{AsyncReadExt, AsyncWriteExt};
        use std::{io, pin::Pin, task::Context};

        struct Fragmented<'a> {
            bytes: &'a [u8],
            pause: bool,
        }

        impl AsyncRead for Fragmented<'_> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut [u8],
            ) -> Poll<io::Result<usize>> {
                self.pause = !self.pause;
                if self.pause {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                let n = buf.len().min(7);
                Poll::Ready(Read::read(&mut self.bytes, &mut buf[..n]))
            }
        }

        futures::executor::block_on(async {
            let chunk = super::BASE64_CHUNK_SIZE_BYTES;
            let data = vec![42; chunk + 1];
            let mut armored = Vec::new();
            {
                let mut writer = ArmoredWriter::wrap_async_output(&mut armored, Format::AsciiArmor);
                AsyncWriteExt::write_all(&mut writer, &data[..chunk])
                    .await
                    .unwrap();
                AsyncWriteExt::write_all(&mut writer, &data[chunk..])
                    .await
                    .unwrap();
                AsyncWriteExt::flush(&mut writer).await.unwrap();
                assert!(writer.inner.len() > chunk / 3 * 4);
                writer.close().await.unwrap();
            }
            armored.extend_from_slice(b" \r\n\t");
            let mut reader = ArmoredReader::from_async_reader(Fragmented {
                bytes: &armored,
                pause: false,
            });
            let mut decoded = Vec::new();
            reader.read_to_end(&mut decoded).await.unwrap();
            assert_eq!(decoded, data);
            assert_eq!(reader.inner.get_ref().bytes.len(), 0);
            assert!(reader.input.stage == super::InputStage::Done);
        });
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_armor_reports_zero_progress_and_rejects_mixed_writer_modes() {
        use futures::io::AllowStdIo;
        use std::{io, pin::Pin};

        struct Blocked;
        impl Write for Blocked {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Ok(0)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut cx = noop_context();
        let mut writer =
            ArmoredWriter::wrap_async_output(AllowStdIo::new(Blocked), Format::AsciiArmor);
        assert!(matches!(
            Pin::new(&mut writer).poll_write(&mut cx, b"data"),
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::WriteZero
        ));
        assert_eq!(
            writer.write(b"wrong mode").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(matches!(writer.finish(), Err(e) if e.kind() == io::ErrorKind::InvalidInput));

        let mut writer =
            ArmoredWriter::wrap_output(AllowStdIo::new(Vec::new()), Format::AsciiArmor).unwrap();
        assert!(matches!(
            Pin::new(&mut writer).poll_close(&mut cx),
            Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::InvalidInput
        ));
        writer.write_all(b"right mode").unwrap();
        let armored = writer.finish().unwrap().into_inner();
        let mut decoded = Vec::new();
        ArmoredReader::new(armored.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, b"right mode");
    }
}

use std::io;
use std::io::{BufRead, Write};

use super::{Decoder, Encoder};

// Keep allocation errors in the convenience helpers' I/O error channel,
// without changing the public BufReader types returned by Decoder::new.
struct BufferedInput<R> {
    source: R,
    data: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl<R> BufferedInput<R> {
    fn new(source: R, capacity: usize) -> io::Result<Self> {
        let mut data = crate::vec_with_capacity(capacity)?;
        data.resize(capacity, 0);
        Ok(Self {
            source,
            data,
            pos: 0,
            filled: 0,
        })
    }
}

impl<R: io::Read> io::Read for BufferedInput<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.filled && out.len() >= self.data.len() {
            return self.source.read(out);
        }
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

impl<R: io::Read> BufRead for BufferedInput<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos == self.filled {
            self.filled = self.source.read(&mut self.data)?;
            self.pos = 0;
        }
        Ok(&self.data[self.pos..self.filled])
    }

    fn consume(&mut self, n: usize) {
        self.pos += n.min(self.filled - self.pos);
    }
}

struct BufferedOutput(Vec<u8>);

impl Write for BufferedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .try_reserve(bytes.len())
            .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How much `copy_encode` (and so `encode_all`) buffers in one go, at most,
/// before it starts compressing.
///
/// A source shorter than this is complete before anything is compressed, so
/// its length is known and can be recorded in the frame header. A longer one
/// is streamed through, its length unknown. This only bounds the memory held
/// at once.
const MAX_BUFFERED: usize = 128 << 10;

/// How much `decode_all` will reserve up front, at most.
///
/// The size comes out of the frame header, which is whatever the data claims
/// it is - so it is capped, or a few bytes of input could ask us for an
/// arbitrary amount of memory. Past this the output just grows as it goes,
/// which is what happens when the header provides no usable size hint.
const MAX_RESERVED: usize = 32 * 1024 * 1024;

/// Reads the content size recorded in the first zstd frame header.
///
/// Returns `None` if the header is invalid or incomplete, or if the frame
/// does not record its content size.
///
/// This is a header claim, not a validation of the compressed payload or a
/// limit on total decoded output. Use it only as a hint for an initial
/// reservation, with a checked conversion and an application-specific cap:
///
/// ```
/// # fn main() -> std::io::Result<()> {
/// let frame = zstd::encode_all(&b"some data"[..], 3)?;
///
/// use std::convert::TryFrom;
/// let mut output = Vec::new();
/// if let Some(size) = zstd::decompressed_size(&frame)
///     .and_then(|size| usize::try_from(size).ok())
///     .filter(|&size| size <= 1024 * 1024)
/// {
///     let _ = output.try_reserve(size);
/// }
/// zstd::stream::copy_decode(&frame[..], &mut output)?;
/// # assert_eq!(output, b"some data");
/// # Ok(())
/// # }
/// ```
pub fn decompressed_size(data: &[u8]) -> Option<u64> {
    zstd_safe::get_frame_content_size(data).ok().flatten()
}

/// Decompress from the given source as if using a `Decoder`.
///
/// The input data must be in the zstd frame format.
///
/// If the first read contains a complete header with a content size, this
/// tries to reserve up to 32 MiB in the output vector before decoding. The
/// reservation is best effort and does not limit total decoded output.
/// To enforce application-specific output or window limits, use a [`Decoder`]
/// with an explicit output budget and [`Decoder::window_log_max()`].
pub fn decode_all<R: io::Read>(source: R) -> io::Result<Vec<u8>> {
    // Peek at the frame header - `fill_buf` does not consume it - so the
    // output can be sized before we start.
    let mut source = BufferedInput::new(source, zstd_safe::DCtx::in_size())?;
    let size = loop {
        match source.fill_buf() {
            // An empty stream is not a zstd frame. Do not read again after EOF.
            Ok([]) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete frame",
                ));
            }
            Ok(header) => break decompressed_size(header),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    };
    let reserve = size.unwrap_or(0).min(MAX_RESERVED as u64) as usize;

    let mut result = BufferedOutput(Vec::new());
    // A failed reservation is not fatal: decoding still works, just without
    // the head start. This also keeps a huge claimed size from aborting.
    let _ = result.0.try_reserve(reserve);

    let mut decoder = Decoder::with_buffer(source)?;
    io::copy(&mut decoder, &mut result)?;
    Ok(result.0)
}

/// Decompress from the given source as if using a `Decoder`.
///
/// Decompressed data will be appended to `destination`. This does not flush
/// `destination`; pass a buffered writer by mutable reference and call its
/// `flush()` afterward to observe any flush error.
pub fn copy_decode<R, W>(source: R, mut destination: W) -> io::Result<()>
where
    R: io::Read,
    W: io::Write,
{
    let mut decoder = Decoder::new(source)?;
    io::copy(&mut decoder, &mut destination)?;
    Ok(())
}

/// Compress all data from the given source as if using an `Encoder`.
///
/// Result will be in the zstd frame format.
///
/// A level of `0` uses zstd's default (currently `3`).
///
/// When the source is shorter than 128 KiB, the frame records its
/// decompressed size as a hint for the decoder (see [`decompressed_size()`]).
/// At or above that threshold, the source is streamed without a known size.
/// Use [`crate::bulk::compress()`] for a slice you already hold,
/// [`compress_file()`] for a stable file, or [`compress_sized()`] when
/// you know the length some other way.
pub fn encode_all<R: io::Read>(source: R, level: i32) -> io::Result<Vec<u8>> {
    let mut result = BufferedOutput(Vec::new());
    copy_encode(source, &mut result, level)?;
    Ok(result.0)
}

/// Compress in-memory data directly when it is shorter than 128 KiB.
///
/// Like [`encode_all()`], this writes a single frame and supplies the size
/// hint for short inputs. Larger inputs use the regular streaming path; use
/// [`compress_sized()`] if those frames also need to carry a size hint.
pub fn encode_slice(data: &[u8], level: i32) -> io::Result<Vec<u8>> {
    if data.len() >= MAX_BUFFERED {
        return encode_all(io::Cursor::new(data), level);
    }
    let mut encoder = Encoder::new(BufferedOutput(Vec::new()), level)?;
    encoder.set_pledged_src_size(Some(data.len() as u64))?;
    encoder.write_all(data)?;
    Ok(encoder.finish()?.0)
}

/// Compress everything from `source`, whose length you already know.
///
/// The length is recorded in the frame header as a hint for the decoder.
/// [`encode_all()`] can only do this for a source shorter than 128 KiB.
///
/// `size` must be exactly how many bytes `source` yields, and cannot be
/// `u64::MAX`, which zstd reserves for an unknown size.
///
/// For data already in a slice, use [`crate::bulk::compress()`], which knows
/// the length without being told. For a file, [`compress_file()`].
///
/// ```
/// # fn main() -> std::io::Result<()> {
/// let data = b"the length of this is known up front";
///
/// let frame = zstd::compress_sized(&data[..], 3, data.len() as u64)?;
///
/// assert_eq!(zstd::decompressed_size(&frame), Some(data.len() as u64));
/// # assert_eq!(zstd::decode_all(&frame[..])?, data);
/// # Ok(())
/// # }
/// ```
pub fn compress_sized<R: io::Read>(
    source: R,
    level: i32,
    size: u64,
) -> io::Result<Vec<u8>> {
    let mut result = BufferedOutput(Vec::new());
    compress_sized_into(source, &mut result, level, size)?;
    Ok(result.0)
}

/// Compress everything from `source`, whose length you already know, into
/// `destination`.
///
/// Like [`copy_encode()`], but records the exact input length in the frame
/// header and starts streaming without probing for EOF first.
///
/// `size` must be exactly how many bytes `source` yields, and cannot be
/// `u64::MAX`, which zstd reserves for an unknown size. An error can leave
/// partial compressed output in `destination`.
///
/// This does not flush `destination`; pass a buffered writer by mutable
/// reference and call its `flush()` afterward to observe any flush error.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let input = std::fs::File::open("input.txt")?;
/// let size = input.metadata()?.len();
/// let output = std::fs::File::create("input.txt.zst")?;
///
/// zstd::compress_sized_into(input, output, 3, size)?;
/// # Ok(())
/// # }
/// ```
pub fn compress_sized_into<R, W>(
    mut source: R,
    destination: W,
    level: i32,
    size: u64,
) -> io::Result<()>
where
    R: io::Read,
    W: io::Write,
{
    if size == u64::MAX {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    let mut encoder = Encoder::new(destination, level)?;
    encoder.set_pledged_src_size(Some(size))?;
    if io::copy(&mut source, &mut encoder)? == 0 && size != 0 {
        // With no preceding write, zstd's first end call overrides the
        // pledge with the amount of input in that call (zero).
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "source ended before its pledged size",
        ));
    }
    encoder.finish()?;
    Ok(())
}

/// Compress the contents of a stable file with an accurate metadata length.
///
/// The metadata length is recorded in the frame as a hint for the decoder.
/// The contents are streamed without loading the whole input into memory.
/// The file must keep the same length while being read; this does not take
/// a snapshot. For devices, pipes or other sources without a reliable metadata
/// length, open the reader separately and use [`encode_all()`] instead.
///
/// That result is still a `Vec`, so for a file large enough that you would
/// rather not have one, use [`compress_file_into()`] instead.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let frame = zstd::compress_file("input.txt", 3)?;
/// # Ok(())
/// # }
/// ```
pub fn compress_file<P: AsRef<std::path::Path>>(
    path: P,
    level: i32,
) -> io::Result<Vec<u8>> {
    let mut result = BufferedOutput(Vec::new());
    compress_file_into(path, &mut result, level)?;
    Ok(result.0)
}

/// Compress the contents of a file into `destination`.
///
/// Like [`compress_file()`], but streams the result rather than returning a
/// `Vec`. The metadata length must match the bytes read; use [`copy_encode()`]
/// with a reader for sources without a reliable metadata length.
///
/// This does not flush `destination`; pass a buffered writer by mutable
/// reference and call its `flush()` afterward to observe any flush error.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let output = std::fs::File::create("input.txt.zst")?;
///
/// zstd::compress_file_into("input.txt", output, 3)?;
/// # Ok(())
/// # }
/// ```
pub fn compress_file_into<P, W>(
    path: P,
    destination: W,
    level: i32,
) -> io::Result<()>
where
    P: AsRef<std::path::Path>,
    W: io::Write,
{
    let file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();

    // Read in chunks the compressor is happy with, rather than leaving
    // `io::copy` to pull from the file 8 KiB at a time.
    let source = BufferedInput::new(file, zstd_safe::CCtx::in_size())?;

    compress_sized_into(source, destination, level, size)
}

/// Compress all data from the given source as if using an `Encoder`.
///
/// Compressed data will be appended to `destination`.
///
/// A level of `0` uses zstd's default (currently `3`).
///
/// As with [`encode_all()`], the frame records the decompressed size when the
/// source is shorter than 128 KiB. This reads up to 128 KiB before feeding
/// the compressor. To start feeding the compressor immediately when the size
/// is unknown, use [`Encoder`] directly.
///
/// This does not flush `destination`; pass a buffered writer by mutable
/// reference and call its `flush()` afterward to observe any flush error.
pub fn copy_encode<R, W>(
    mut source: R,
    destination: W,
    level: i32,
) -> io::Result<()>
where
    R: io::Read,
    W: io::Write,
{
    let mut encoder = Encoder::new(destination, level)?;

    // Read the beginning first: if the source ends there, we know its length,
    // and pledging it is what gets the frame to record it.
    // Grow the prefix incrementally with fallible reservations so short
    // sources need only a small buffer.
    let mut head = Vec::new();
    let mut len = 0;
    while len < MAX_BUFFERED {
        if len == head.len() {
            let grow = len.max(64).min(MAX_BUFFERED - len);
            head.try_reserve_exact(grow)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            head.resize(len + grow, 0);
        }
        match source.read(&mut head[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    head.truncate(len);
    let complete = head.len() < MAX_BUFFERED;
    if complete {
        encoder.set_pledged_src_size(Some(head.len() as u64))?;
    }

    encoder.write_all(&head)?;
    drop(head);

    // Past its end, a source should not be read again: a terminal, for one,
    // would wait for more input instead of reporting the end a second time.
    if !complete {
        io::copy(&mut source, &mut encoder)?;
    }
    encoder.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impossible_input_buffer_capacity_is_an_io_error() {
        assert!(matches!(
            BufferedInput::new(io::empty(), usize::MAX),
            Err(ref error) if error.kind() == io::ErrorKind::OutOfMemory
        ));
    }

    #[test]
    fn decode_retries_interrupted_probe_and_accepts_short_reads() {
        let payload = b"a valid frame with a fragmented header";
        let frame = encode_all(&payload[..], 0).unwrap();
        assert_eq!(decode_all(frame.as_slice()).unwrap(), payload);

        struct Fragmented<'a> {
            interrupt: bool,
            input: &'a [u8],
        }
        impl io::Read for Fragmented<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if std::mem::replace(&mut self.interrupt, false) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let limit = output.len().min(1);
                io::Read::read(&mut self.input, &mut output[..limit])
            }
        }

        assert_eq!(
            decode_all(Fragmented {
                interrupt: true,
                input: frame.as_slice(),
            })
            .unwrap(),
            payload
        );
    }

    #[test]
    fn decode_preserves_initial_error_and_does_not_reread_eof() {
        struct Fault(Option<io::Result<usize>>);
        impl io::Read for Fault {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.0.take().unwrap_or_else(|| {
                    Err(io::ErrorKind::PermissionDenied.into())
                })
            }
        }

        let error = decode_all(Fault(Some(Ok(0)))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let error =
            decode_all(Fault(Some(Err(io::ErrorKind::BrokenPipe.into()))))
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn exact_pledge_rejects_mismatches_and_reserved_size() {
        let payload = b"known-length payload";
        let size = payload.len() as u64;
        let frame = compress_sized(&payload[..], 0, size).unwrap();
        assert_eq!(decompressed_size(&frame), Some(size));
        assert_eq!(decode_all(frame.as_slice()).unwrap(), payload);

        assert!(compress_sized(&payload[..], 0, size - 1).is_err());
        assert!(compress_sized(&payload[..], 0, size + 1).is_err());
        assert!(compress_sized(io::empty(), 0, 1).is_err());
        let empty = compress_sized(io::empty(), 0, 0).unwrap();
        assert_eq!(decompressed_size(&empty), Some(0));
        assert!(decode_all(empty.as_slice()).unwrap().is_empty());

        let error = compress_sized(&payload[..], 0, u64::MAX).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn prefix_size_threshold_preserves_round_trips() {
        for len in [0, 1, MAX_BUFFERED - 1, MAX_BUFFERED, MAX_BUFFERED + 1] {
            let payload = vec![b'z'; len];
            let frame = encode_all(payload.as_slice(), 0).unwrap();
            let expected_size = (len < MAX_BUFFERED).then_some(len as u64);
            assert_eq!(decompressed_size(&frame), expected_size);
            assert_eq!(decode_all(frame.as_slice()).unwrap(), payload);
        }
    }

    #[test]
    fn size_hint_describes_only_the_first_frame() {
        let mut frames = encode_all(&b"first"[..], 0).unwrap();
        assert_eq!(decompressed_size(&frames[..1]), None);
        frames.extend_from_slice(&encode_all(&b"second"[..], 0).unwrap());
        assert_eq!(decompressed_size(&frames), Some(5));
        assert_eq!(decode_all(frames.as_slice()).unwrap(), b"firstsecond");
    }

    #[test]
    fn regular_file_records_its_size() {
        use std::fs;
        use std::path::PathBuf;

        struct TempFile(PathBuf);
        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }

        let name = format!(
            "kd4-zstd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let path = std::env::temp_dir().join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let path = TempFile(path);
        let data = b"test data for a regular file";
        file.write_all(data).unwrap();
        drop(file);

        let frame = compress_file(&path.0, 0).unwrap();
        assert_eq!(decompressed_size(&frame), Some(data.len() as u64));
        assert_eq!(decode_all(frame.as_slice()).unwrap(), data);
    }

    #[test]
    fn caller_can_observe_buffered_destination_flush_error() {
        struct FailingSink;
        impl Write for FailingSink {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let payload = b"fits in the caller's buffer";
        let frame = encode_all(&payload[..], 0).unwrap();
        let mut sink = io::BufWriter::new(FailingSink);
        copy_decode(frame.as_slice(), &mut sink).unwrap();
        assert_eq!(
            sink.flush().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let mut sink = io::BufWriter::new(FailingSink);
        copy_encode(&payload[..], &mut sink, 0).unwrap();
        assert_eq!(
            sink.flush().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let mut sink = io::BufWriter::new(FailingSink);
        compress_sized_into(&payload[..], &mut sink, 0, payload.len() as u64)
            .unwrap();
        assert_eq!(
            sink.flush().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}

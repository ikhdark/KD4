//! Common helpers for performing I/O.

use std::io::{self, Read, Stderr, Write};

use io_tee::{TeeReader, TeeWriter};

#[cfg(feature = "plugin")]
use io_tee::ReadExt;

/// A wrapper around a reader that optionally tees its input to `stderr` for this process.
pub enum DebugReader<R: Read> {
    Off(R),
    On(TeeReader<R, Stderr>),
}

impl<R: Read> DebugReader<R> {
    #[cfg(feature = "plugin")]
    #[cfg_attr(docsrs, doc(cfg(feature = "plugin")))]
    pub(crate) fn new(reader: R, debug_enabled: bool) -> Self {
        if debug_enabled {
            DebugReader::On(reader.tee_dbg())
        } else {
            DebugReader::Off(reader)
        }
    }
}

impl<R: Read> Read for DebugReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Off(reader) => reader.read(buf),
            Self::On(reader) => {
                let result = reader.reader_mut().read(buf);
                trace_read(reader.writer_mut(), buf, result)
            }
        }
    }
}

fn trace_read(
    mut diagnostic: impl Write,
    buf: &[u8],
    result: io::Result<usize>,
) -> io::Result<usize> {
    let n = result?;
    // Debug logging is best effort; these bytes were already consumed.
    let _ = diagnostic.write_all(&buf[..n]);
    Ok(n)
}

#[cfg(test)]
#[test]
fn diagnostic_failure_preserves_successful_read() {
    struct Broken;

    impl Write for Broken {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert_eq!(bytes, b"abc");
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            unreachable!()
        }
    }

    let mut input = &b"abc"[..];
    let mut buffer = [0; 8];
    let result = input.read(&mut buffer);
    assert_eq!(trace_read(Broken, &buffer, result).unwrap(), 3);
    assert!(input.is_empty());
}

/// A wrapper around a writer that optionally tees its output to `stderr` for this process.
pub enum DebugWriter<W: Write> {
    Off(W),
    On(TeeWriter<W, Stderr>),
}

impl<W: Write> Write for DebugWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Off(writer) => writer.write(buf),
            Self::On(writer) => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Off(writer) => writer.flush(),
            Self::On(writer) => writer.flush(),
        }
    }
}

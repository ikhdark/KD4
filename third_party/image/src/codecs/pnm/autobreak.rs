//! Insert line breaks between written buffers when they would overflow the line length.
use std::io;

// The pnm standard says to insert line breaks after 70 characters. Assumes that no line breaks
// are actually written. We have to be careful to fully commit buffers or not commit them at all,
// otherwise we might insert a newline in the middle of a token.
pub(crate) struct AutoBreak<W: io::Write> {
    wrapped: W,
    line_capacity: usize,
    line: Vec<u8>,
    has_newline: bool,
    panicked: bool, // see https://github.com/rust-lang/rust/issues/30888
}

impl<W: io::Write> AutoBreak<W> {
    pub(crate) fn new(writer: W, line_capacity: usize) -> io::Result<Self> {
        let mut line = Vec::new();
        line.try_reserve_exact(line_capacity + 1)?;
        Ok(AutoBreak {
            wrapped: writer,
            line_capacity,
            line,
            has_newline: false,
            panicked: false,
        })
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        // from BufWriter
        let mut written = 0;
        let len = self.line.len();
        let mut ret = Ok(());
        while written < len {
            self.panicked = true;
            let r = self.wrapped.write(&self.line[written..]);
            self.panicked = false;
            match r {
                Ok(0) => {
                    ret = Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write the buffered data",
                    ));
                    break;
                }
                Ok(n) => written += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    ret = Err(e);
                    break;
                }
            }
        }
        if written > 0 {
            self.line.drain(..written);
        }
        ret
    }
}

impl<W: io::Write> io::Write for AutoBreak<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.has_newline {
            self.flush_buf()?;
            self.has_newline = false;
        }

        if !self.line.is_empty() && self.line.len() + buffer.len() > self.line_capacity {
            self.line.push(b'\n');
            self.has_newline = true;
            self.flush_buf()?;
            self.has_newline = false;
        }

        self.line.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()?;
        self.wrapped.flush()
    }
}

impl<W: io::Write> Drop for AutoBreak<W> {
    fn drop(&mut self) {
        if !self.panicked {
            let _r = self.flush_buf();
            // internal writer flushed automatically by Drop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_aligned_writes() {
        let mut output = Vec::new();

        {
            let mut writer = AutoBreak::new(&mut output, 10).unwrap();
            writer.write_all(b"0123456789").unwrap();
            writer.write_all(b"0123456789").unwrap();
        }

        assert_eq!(output.as_slice(), b"0123456789\n0123456789");
    }

    #[test]
    fn retries_a_partial_line_without_an_extra_newline() {
        #[derive(Default)]
        struct OnceError {
            bytes: Vec<u8>,
            writes: usize,
            flushes: usize,
        }

        impl io::Write for OnceError {
            fn write(&mut self, input: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                match self.writes {
                    1 => self.bytes.write(&input[..1]),
                    2 => Err(io::ErrorKind::WouldBlock.into()),
                    _ => self.bytes.write(input),
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let mut output = OnceError::default();
        {
            let mut writer = AutoBreak::new(&mut output, 3).unwrap();
            writer.write_all(b"abc").unwrap();
            assert_eq!(
                writer.write(b"def").unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            writer.write_all(b"def").unwrap();
            writer.flush().unwrap();
        }
        assert_eq!(output.bytes, b"abc\ndef");
        assert_eq!(output.flushes, 1);
    }

    #[test]
    fn test_greater_writes() {
        let mut output = Vec::new();

        {
            let mut writer = AutoBreak::new(&mut output, 10).unwrap();
            writer.write_all(b"012").unwrap();
            writer.write_all(b"345").unwrap();
            writer.write_all(b"0123456789").unwrap();
            writer.write_all(b"012345678910").unwrap();
            writer.write_all(b"_").unwrap();
        }

        assert_eq!(output.as_slice(), b"012345\n0123456789\n012345678910\n_");
    }
}

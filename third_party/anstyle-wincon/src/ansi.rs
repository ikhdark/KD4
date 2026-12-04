//! Low-level ANSI-styling

/// Write some ANSI colored text.
///
/// Only the requested colors are reset to their defaults after writing.
/// Cleanup is best effort, and a positive payload count takes precedence
/// over a subsequent cleanup error. Empty payloads do not touch the writer.
pub fn write_colored<S: std::io::Write + ?Sized>(
    stream: &mut S,
    fg: Option<anstyle::AnsiColor>,
    bg: Option<anstyle::AnsiColor>,
    data: &[u8],
) -> std::io::Result<usize> {
    if data.is_empty() {
        return Ok(0);
    }
    if fg.is_none() && bg.is_none() {
        return stream.write(data);
    }

    let mut reset_fg = false;
    let mut reset_bg = false;
    let write = (|| {
        if let Some(fg) = fg {
            reset_fg = true;
            write!(stream, "{}", fg.render_fg())?;
        }
        if let Some(bg) = bg {
            reset_bg = true;
            write!(stream, "{}", bg.render_bg())?;
        }
        stream.write(data)
    })();
    // Attempt restoration even if setup produced only a prefix or writing
    // the payload failed. Terminals may not recover from partial escapes.
    let reset: &[u8] = match (reset_fg, reset_bg) {
        (false, false) => unreachable!("a colored write was requested"),
        (true, false) => b"\x1b[39m",
        (false, true) => b"\x1b[49m",
        (true, true) => b"\x1b[39;49m",
    };
    let cleanup = stream.write_all(reset);
    crate::stream::finish_write(write, cleanup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anstyle::AnsiColor::*;
    use std::io::{self, Write};

    #[derive(Default)]
    struct Sink {
        attempts: Vec<Vec<u8>>,
        delivered: Vec<u8>,
        size: Option<usize>,
        fail_first: Option<usize>,
        fail_reset: bool,
    }

    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.attempts.push(data.to_vec());
            if self.fail_first == Some(self.attempts.len()) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if self.fail_reset && data.starts_with(b"\x1b[39") {
                self.fail_reset = false;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = if data.starts_with(b"\x1b[") {
                data.len()
            } else {
                self.size.unwrap_or(data.len()).min(data.len())
            };
            self.delivered.extend_from_slice(&data[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("ANSI styling must not flush");
        }
    }

    #[test]
    fn reset_failure_keeps_full_and_partial_payload_progress() {
        let data = b"abc";
        for size in [1, data.len()] {
            let mut sink = Sink {
                size: Some(size),
                fail_reset: true,
                ..Sink::default()
            };
            let mut buf = &data[..];
            while !buf.is_empty() {
                let n = write_colored(&mut sink, Some(Red), None, buf).unwrap();
                assert_eq!(n, size.min(buf.len()));
                buf = &buf[n..];
            }
            let payload: Vec<u8> = sink
                .delivered
                .split(|&b| b == b'm')
                .flat_map(|chunk| chunk.iter().copied().take_while(|&b| b != 0x1b))
                .collect();
            assert_eq!(payload, data);
        }
    }

    #[test]
    fn errors_attempt_cleanup_and_keep_primary_error() {
        for fail in 1..=3 {
            let mut sink = Sink {
                fail_first: Some(fail),
                ..Sink::default()
            };
            let error = write_colored(&mut sink, Some(Red), Some(Blue), b"bad").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            let reset: &[u8] = if fail == 1 {
                b"\x1b[39m"
            } else {
                b"\x1b[39;49m"
            };
            assert_eq!(sink.attempts.last().unwrap(), reset);
            assert_eq!(write_colored(&mut sink, None, None, b"later").unwrap(), 5);
            assert!(sink.delivered.ends_with(&[reset, b"later"].concat()));
        }

        let mut sink = Sink {
            fail_first: Some(3),
            fail_reset: true,
            ..Sink::default()
        };
        let error = write_colored(&mut sink, Some(Red), Some(Blue), b"bad").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(!sink.fail_reset, "cleanup was not attempted");
    }

    #[test]
    fn empty_plain_foreground_background_and_combined_paths() {
        let mut sink = Sink::default();
        assert_eq!(write_colored(&mut sink, Some(Red), None, b"").unwrap(), 0);
        assert!(sink.attempts.is_empty());
        for (fg, bg, expected) in [
            (None, None, &b"x"[..]),
            (Some(Red), None, &b"\x1b[31mx\x1b[39m"[..]),
            (None, Some(Blue), &b"\x1b[44mx\x1b[49m"[..]),
            (Some(Red), Some(Blue), &b"\x1b[31m\x1b[44mx\x1b[39;49m"[..]),
        ] {
            sink.delivered.clear();
            assert_eq!(write_colored(&mut sink, fg, bg, b"x").unwrap(), 1);
            assert_eq!(sink.delivered, expected);
        }

        let mut sink = Sink {
            size: Some(0),
            fail_reset: true,
            ..Sink::default()
        };
        let err = write_colored(&mut sink, Some(Red), None, b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }
}

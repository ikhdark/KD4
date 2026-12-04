use crate::adapter::StripBytes;
use crate::stream::AsLockedWrite;
use crate::stream::IsTerminal;

/// Only pass printable data to the inner `Write`
#[derive(Debug)]
pub struct StripStream<S>
where
    S: std::io::Write,
{
    raw: S,
    state: StripBytes,
}

impl<S> StripStream<S>
where
    S: std::io::Write,
{
    /// Only pass printable data to the inner `Write`
    #[inline]
    pub fn new(raw: S) -> Self {
        Self {
            raw,
            state: Default::default(),
        }
    }

    /// Get the wrapped [`std::io::Write`]
    #[inline]
    pub fn into_inner(self) -> S {
        self.raw
    }

    /// Get the wrapped [`std::io::Write`]
    #[inline]
    pub fn as_inner(&self) -> &S {
        &self.raw
    }
}

impl<S> StripStream<S>
where
    S: std::io::Write,
    S: IsTerminal,
{
    /// Returns `true` if the descriptor/handle refers to a terminal/tty.
    #[inline]
    pub fn is_terminal(&self) -> bool {
        self.raw.is_terminal()
    }
}

impl StripStream<std::io::Stdout> {
    /// Get exclusive access to the `StripStream`
    ///
    /// Why?
    /// - Faster performance when writing in a loop
    /// - Avoid other threads interleaving output with the current thread
    #[inline]
    pub fn lock(self) -> StripStream<std::io::StdoutLock<'static>> {
        StripStream {
            raw: self.raw.lock(),
            state: self.state,
        }
    }
}

impl StripStream<std::io::Stderr> {
    /// Get exclusive access to the `StripStream`
    ///
    /// Why?
    /// - Faster performance when writing in a loop
    /// - Avoid other threads interleaving output with the current thread
    #[inline]
    pub fn lock(self) -> StripStream<std::io::StderrLock<'static>> {
        StripStream {
            raw: self.raw.lock(),
            state: self.state,
        }
    }
}

impl<S> std::io::Write for StripStream<S>
where
    S: std::io::Write,
    S: AsLockedWrite,
{
    // Must forward all calls to ensure locking happens appropriately
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        write(&mut self.raw.as_locked_write(), &mut self.state, buf)
    }
    #[inline]
    fn write_vectored(&mut self, bufs: &[std::io::IoSlice<'_>]) -> std::io::Result<usize> {
        let buf = bufs
            .iter()
            .find(|b| !b.is_empty())
            .map(|b| &**b)
            .unwrap_or(&[][..]);
        self.write(buf)
    }
    // is_write_vectored: nightly only
    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        self.raw.as_locked_write().flush()
    }
    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        write_all(&mut self.raw.as_locked_write(), &mut self.state, buf)
    }
    // write_all_vectored: nightly only
    #[inline]
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
        write_fmt(&mut self.raw.as_locked_write(), &mut self.state, args)
    }
}

fn write(
    raw: &mut dyn std::io::Write,
    state: &mut StripBytes,
    buf: &[u8],
) -> std::io::Result<usize> {
    // A caller can retry the unaccepted suffix with no knowledge of our
    // parser state. Limit lookahead and make one fallible write per call.
    const SCAN_LIMIT: usize = 4096;
    let buf = &buf[..buf.len().min(SCAN_LIMIT)];
    let mut next = state.clone();
    let Some(printable) = next.strip_next(buf).next() else {
        *state = next;
        return Ok(buf.len());
    };
    let written = raw.write(printable)?;
    if written == 0 {
        return Ok(0);
    }

    let accepted = offset_to(buf, printable) + written;
    if written == printable.len() {
        *state = next;
    } else {
        state.strip_next(&buf[..accepted]).last();
    }
    Ok(accepted)
}

fn write_all(
    raw: &mut dyn std::io::Write,
    state: &mut StripBytes,
    mut buf: &[u8],
) -> std::io::Result<()> {
    while !buf.is_empty() {
        let mut next = state.clone();
        let Some(printable) = next.strip_next(buf).next() else {
            *state = next;
            break;
        };
        let start = offset_to(buf, printable);
        // The caller asked us to consume the entire buffer. Keep the already
        // parsed span across short writes instead of rescanning each suffix.
        let mut written = 0;
        while written < printable.len() {
            let error = match raw.write(&printable[written..]) {
                Ok(0) => std::io::ErrorKind::WriteZero.into(),
                Ok(n) => {
                    written += n;
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => e,
            };
            if written != 0 {
                state.strip_next(&buf[..start + written]).last();
            }
            return Err(error);
        }
        *state = next;
        buf = &buf[start + written..];
    }
    Ok(())
}

fn write_fmt(
    raw: &mut dyn std::io::Write,
    state: &mut StripBytes,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<()> {
    let write_all = |buf: &[u8]| write_all(raw, state, buf);
    crate::fmt::Adapter::new(write_all).write_fmt(args)
}

#[inline]
fn offset_to(total: &[u8], subslice: &[u8]) -> usize {
    let total = total.as_ptr();
    let subslice = subslice.as_ptr();

    debug_assert!(
        total <= subslice,
        "`Offset::offset_to` only accepts slices of `self`"
    );
    subslice as usize - total as usize
}

#[cfg(test)]
mod test {
    use super::*;
    use proptest::prelude::*;
    use std::io::Write as _;

    #[test]
    fn partial_writes_and_transient_failures_commit_only_accepted_input() {
        use std::collections::VecDeque;
        use std::io::{ErrorKind, Result};

        #[derive(Default)]
        struct Raw {
            result: VecDeque<Result<usize>>,
            output: Vec<u8>,
        }
        impl std::io::Write for Raw {
            fn write(&mut self, data: &[u8]) -> Result<usize> {
                let n = self
                    .result
                    .pop_front()
                    .unwrap_or(Ok(data.len()))?
                    .min(data.len());
                self.output.extend_from_slice(&data[..n]);
                Ok(n)
            }
            fn flush(&mut self) -> Result<()> {
                Ok(())
            }
        }

        let mut raw = Raw::default();
        let mut stream = StripStream::new(&mut raw as &mut dyn std::io::Write);
        stream.write_all(b"old").unwrap();
        assert_eq!(stream.write(b"A\x1b[31mB").unwrap(), 1);
        stream.write_all(b"\x1b[31mB").unwrap();
        drop(stream);
        assert_eq!(raw.output, b"oldAB");

        for failure in [
            Ok(0),
            Err(ErrorKind::Interrupted.into()),
            Err(ErrorKind::WouldBlock.into()),
        ] {
            let mut raw = Raw {
                result: [failure].into(),
                ..Default::default()
            };
            let mut state = StripBytes::new();
            if let Ok(n) = write(&mut raw, &mut state, b"A\x1b[") {
                assert_eq!(n, 0);
            }
            write_all(&mut raw, &mut state, b"HELLO").unwrap();
            assert_eq!(raw.output, b"HELLO");
        }

        let mut raw = Raw {
            result: [Ok(1), Err(ErrorKind::Interrupted.into()), Ok(1), Ok(1)].into(),
            ..Default::default()
        };
        let mut state = StripBytes::new();
        write_all(&mut raw, &mut state, "ABö\x1b[".as_bytes()).unwrap();
        write_all(&mut raw, &mut state, b"31mC").unwrap();
        assert_eq!(raw.output, "ABöC".as_bytes());

        let mut raw = Raw {
            result: [Ok(1), Err(ErrorKind::WouldBlock.into())].into(),
            ..Default::default()
        };
        let mut state = StripBytes::new();
        let data = b"A\x1b[31mB";
        let n = write(&mut raw, &mut state, data).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            write(&mut raw, &mut state, &data[n..]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        write_all(&mut raw, &mut state, &data[n..]).unwrap();
        assert_eq!(raw.output, b"AB");
    }

    #[test]
    fn lookahead_does_not_invalidate_an_accepted_utf8_prefix() {
        let mut stream = StripStream::new(Vec::new());
        assert_eq!(stream.write(b"\xc2\x1b[31m").unwrap(), 1);
        // The caller is not required to retry bytes that were not accepted.
        stream.write_all(b"\xa2!").unwrap();
        assert_eq!(stream.into_inner(), "¢!".as_bytes());
    }

    #[test]
    fn write_all_offers_bulk_plain_text_as_one_span() {
        let input = vec![b'X'; 16_384];
        let mut writer = BulkWriter(None);
        write_all(&mut writer, &mut StripBytes::new(), &input).unwrap();
        assert_eq!(writer.0, Some(input.len()));
    }

    struct BulkWriter(Option<usize>);
    impl std::io::Write for BulkWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            assert!(self.0.replace(bytes.len()).is_none());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_writer_lookahead_is_bounded() {
        let input = vec![b'A'; 16_384];
        let mut scanned_offer = 0;
        let mut rest = input.as_slice();
        let mut writer = Short(&mut scanned_offer);
        let mut state = StripBytes::new();
        while !rest.is_empty() {
            let n = write(&mut writer, &mut state, rest).unwrap();
            assert_eq!(n, 1);
            rest = &rest[n..];
        }
        assert!(scanned_offer <= input.len() * 4096);
    }

    struct Short<'a>(&'a mut usize);
    impl std::io::Write for Short<'_> {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            assert!(!data.is_empty());
            *self.0 += data.len();
            Ok(1)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn write_all_no_escapes(s in "\\PC*") {
            let buffer = Vec::new();
            let mut stream = StripStream::new(buffer);
            stream.write_all(s.as_bytes()).unwrap();
            let buffer = stream.into_inner();
            let actual = std::str::from_utf8(buffer.as_ref()).unwrap();
            assert_eq!(s, actual);
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn write_byte_no_escapes(s in "\\PC*") {
            let buffer = Vec::new();
            let mut stream = StripStream::new(buffer);
            for byte in s.as_bytes() {
                stream.write_all(&[*byte]).unwrap();
            }
            let buffer = stream.into_inner();
            let actual = std::str::from_utf8(buffer.as_ref()).unwrap();
            assert_eq!(s, actual);
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn write_all_random(s in any::<Vec<u8>>()) {
            let buffer = Vec::new();
            let mut stream = StripStream::new(buffer);
            stream.write_all(s.as_slice()).unwrap();
            let buffer = stream.into_inner();
            for byte in &buffer {
                assert!(!byte.is_ascii_control() || byte.is_ascii_whitespace(), "{s:?} -> {buffer:?}: {byte:#04x}");
            }
        }

        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn write_byte_random(s in any::<Vec<u8>>()) {
            let buffer = Vec::new();
            let mut stream = StripStream::new(buffer);
            for byte in s.as_slice() {
                stream.write_all(&[*byte]).unwrap();
            }
            let buffer = stream.into_inner();
            for byte in &buffer {
                assert!(!byte.is_ascii_control() || byte.is_ascii_whitespace(), "{s:?} -> {buffer:?}: {byte:#04x}");
            }
        }
    }
}

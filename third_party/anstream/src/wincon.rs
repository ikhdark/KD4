use crate::adapter::WinconBytes;
use crate::stream::AsLockedWrite;
use crate::stream::{IsTerminal, RawStream};
use std::io::{self, Write};

/// Only pass printable data to the inner `Write`
#[cfg(feature = "wincon")] // here mostly for documentation purposes
#[derive(Debug)]
pub struct WinconStream<S> {
    raw: S,
    // `WinconBytes` is especially large compared to other variants of `AutoStream`, so boxing it
    // here so `AutoStream` doesn't have to discard one allocation and create another one when
    // calling `AutoStream::lock`
    state: Box<RunState>,
}

impl<S> WinconStream<S> {
    /// Only pass printable data to the inner `Write`
    #[inline]
    pub fn new(raw: S) -> Self {
        Self {
            raw,
            state: Default::default(),
        }
    }

    /// Get the wrapped writer.
    ///
    /// Flush first if a short underlying write may have split a rendered UTF-8
    /// character. Any pending tail is discarded by this operation.
    #[inline]
    pub fn into_inner(self) -> S {
        self.raw
    }

    /// Get the wrapped [`io::Write`]
    #[inline]
    pub fn as_inner(&self) -> &S {
        &self.raw
    }
}

impl<S> WinconStream<S>
where
    S: IsTerminal,
{
    /// Returns `true` if the descriptor/handle refers to a terminal/tty.
    #[inline]
    pub fn is_terminal(&self) -> bool {
        self.raw.is_terminal()
    }
}

impl WinconStream<io::Stdout> {
    /// Get exclusive access to the `WinconStream`
    ///
    /// Why?
    /// - Faster performance when writing in a loop
    /// - Avoid other threads interleaving output with the current thread
    #[inline]
    pub fn lock(self) -> WinconStream<io::StdoutLock<'static>> {
        WinconStream {
            raw: self.raw.lock(),
            state: self.state,
        }
    }
}

impl WinconStream<io::Stderr> {
    /// Get exclusive access to the `WinconStream`
    ///
    /// Why?
    /// - Faster performance when writing in a loop
    /// - Avoid other threads interleaving output with the current thread
    #[inline]
    pub fn lock(self) -> WinconStream<io::StderrLock<'static>> {
        WinconStream {
            raw: self.raw.lock(),
            state: self.state,
        }
    }
}

impl<S> Write for WinconStream<S>
where
    S: AsLockedWrite,
{
    // Must forward all calls to ensure locking happens appropriately
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut raw = self.raw.as_locked_write();
        self.state
            .write(&mut |colors, buf| write_colored(&mut raw, colors, buf), buf)
    }
    #[inline]
    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        let buf = bufs
            .iter()
            .find(|b| !b.is_empty())
            .map(|b| &**b)
            .unwrap_or(&[][..]);
        self.write(buf)
    }
    // is_write_vectored: nightly only
    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        let mut raw = self.raw.as_locked_write();
        self.state
            .drain(&mut |colors, buf| write_colored(&mut raw, colors, buf))?;
        raw.flush()
    }
    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        let mut raw = self.raw.as_locked_write();
        self.state
            .write_all(&mut |colors, buf| write_colored(&mut raw, colors, buf), buf)
    }
    // write_all_vectored: nightly only
    #[inline]
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
        let mut raw = self.raw.as_locked_write();
        let write_all = |buf: &[u8]| {
            self.state
                .write_all(&mut |colors, buf| write_colored(&mut raw, colors, buf), buf)
        };
        crate::fmt::Adapter::new(write_all).write_fmt(args)
    }
}

type Colors = (Option<anstyle::AnsiColor>, Option<anstyle::AnsiColor>);

#[derive(Debug, Default)]
struct RunState {
    parser: WinconBytes,
    tail: [u8; 4],
    tail_start: usize,
    tail_end: usize,
    tail_colors: Colors,
    deferred: Option<io::Error>,
}

struct Progress {
    written: usize,
    after: Option<io::Error>,
}

impl RunState {
    fn drain(
        &mut self,
        write: &mut impl FnMut(Colors, &[u8]) -> io::Result<Progress>,
    ) -> io::Result<()> {
        if let Some(error) = self.deferred.take() {
            return Err(error);
        }
        while self.tail_start < self.tail_end {
            match write(self.tail_colors, &self.tail[self.tail_start..self.tail_end]) {
                Ok(Progress { written, after }) => {
                    self.tail_start += written;
                    if let Some(error) = after {
                        return Err(error);
                    }
                    if written == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn write(
        &mut self,
        write: &mut impl FnMut(Colors, &[u8]) -> io::Result<Progress>,
        buf: &[u8],
    ) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.drain(write)?;

        // Bound lookahead, use stack storage rather than allocating an owned
        // String per run, and merge styles that render with the same colors.
        const LIMIT: usize = 1024;
        let mut printable = [0; LIMIT];
        let mut len = 0;
        let mut consumed = 0;
        let mut next = self.parser.clone();
        let mut colors = effective_colors(next.style());
        for &byte in buf.iter().take(LIMIT) {
            if len + 4 > LIMIT {
                break;
            }
            consumed += 1;
            if let Some(c) = next.advance(byte) {
                len += c.encode_utf8(&mut printable[len..len + 4]).len();
            }
            let new = effective_colors(next.style());
            if new != colors {
                if len != 0 {
                    break;
                }
                colors = new;
            }
        }
        if len == 0 {
            self.parser = next;
            return Ok(consumed);
        }

        let Progress { written, after } = write(colors, &printable[..len])?;
        if written == 0 {
            if let Some(error) = after {
                return Err(error);
            }
            return Ok(0);
        }
        self.deferred = after;
        if written == len {
            self.parser = next;
            return Ok(consumed);
        }

        // Replay only up to the source byte that generated the last accepted
        // output byte. If the writer split a code point, keep the rest of that
        // one code point so the caller need not retry already-accepted input.
        let mut remaining = written;
        for (index, &byte) in buf[..consumed].iter().enumerate() {
            if let Some(c) = self.parser.advance(byte) {
                if remaining <= c.len_utf8() {
                    if remaining < c.len_utf8() {
                        self.tail_end = c.encode_utf8(&mut self.tail).len();
                        self.tail_start = remaining;
                        self.tail_colors = colors;
                    }
                    return Ok(index + 1);
                }
                remaining -= c.len_utf8();
            }
        }
        unreachable!("writer reported a count greater than the offered output");
    }

    fn write_all(
        &mut self,
        write: &mut impl FnMut(Colors, &[u8]) -> io::Result<Progress>,
        mut buf: &[u8],
    ) -> io::Result<()> {
        if !buf.is_empty()
            && self.parser.is_ground()
            && buf
                .iter()
                .all(|byte| matches!(byte, b' '..=b'~' | b'\n' | b'\r' | b'\t'))
        {
            self.drain(write)?;
            let colors = effective_colors(self.parser.style());
            while !buf.is_empty() {
                match write(colors, buf) {
                    Ok(Progress {
                        after: Some(error), ..
                    }) => return Err(error),
                    Ok(Progress { written: 0, .. }) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(Progress { written, .. }) => buf = &buf[written..],
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            return Ok(());
        }
        while !buf.is_empty() {
            match self.write(write, buf) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => buf = &buf[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        self.drain(write)
    }
}

fn effective_colors(style: anstyle::Style) -> Colors {
    (
        style.get_fg_color().and_then(cap_wincon_color),
        style.get_bg_color().and_then(cap_wincon_color),
    )
}

fn write_colored(raw: &mut impl RawStream, (fg, bg): Colors, data: &[u8]) -> io::Result<Progress> {
    if fg.is_none() && bg.is_none() {
        return Ok(Progress {
            written: raw.write(data)?,
            after: None,
        });
    }
    let initial = crate::stream::output_handle(raw)
        .filter(|handle| crate::windows::console_mode(*handle).is_some())
        .map(|handle| anstyle_wincon::windows::get_colors(&handle))
        .transpose()?;
    if let Some((initial_fg, initial_bg)) = initial {
        use anstyle_wincon::windows::set_colors;
        raw.flush()?;
        let mut handle = crate::stream::output_handle(raw).expect("native console handle");
        set_colors(
            &mut handle,
            fg.unwrap_or(initial_fg),
            bg.unwrap_or(initial_bg),
        )?;
        let written = raw.write(data);
        let flushed = raw.flush();
        let mut handle = crate::stream::output_handle(raw).expect("native console handle");
        // Always attempt restoration, even if the write or flush failed.
        let restored = set_colors(&mut handle, initial_fg, initial_bg);
        Ok(Progress {
            written: written?,
            after: flushed.and(restored).err(),
        })
    } else {
        // Explicit WinconStream on non-console writers has historically
        // regenerated basic ANSI colors rather than dropping them.
        if let Some(color) = fg {
            write!(raw, "{}", color.render_fg())?;
        }
        if let Some(color) = bg {
            write!(raw, "{}", color.render_bg())?;
        }
        let written = raw.write(data);
        let reset = write!(raw, "{}", anstyle::Reset.render());
        Ok(Progress {
            written: written?,
            after: reset.err(),
        })
    }
}

fn cap_wincon_color(color: anstyle::Color) -> Option<anstyle::AnsiColor> {
    match color {
        anstyle::Color::Ansi(c) => Some(c),
        anstyle::Color::Ansi256(c) => c.into_ansi(),
        anstyle::Color::Rgb(_) => None,
    }
}

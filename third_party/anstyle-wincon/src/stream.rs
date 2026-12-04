/// Extend `std::io::Write` with wincon styling
pub trait WinconStream {
    /// Write some payload bytes, optionally applying foreground or background color.
    ///
    /// An empty payload is a no-op for the built-in streams. Otherwise the
    /// accepted payload count can be short; retry only the unwritten suffix.
    /// The built-in implementations attempt cleanup even after errors. If
    /// cleanup fails after accepting a positive byte count, they report that
    /// count instead of the cleanup error (which could cause a replay).
    ///
    /// On native Windows stdout and stderr, omitted colors and other console
    /// attributes are preserved, and the prior attributes are restored when
    /// possible. Plain writes also work when redirected to a pipe or file;
    /// a style request still requires a console screen buffer.
    /// An unsuccessful flush may leave some accepted bytes buffered;
    /// if they drain later, their color is not guaranteed. Calls through this
    /// trait on typed standard streams are coordinated with one another, not
    /// with direct writes, unrelated console APIs, or other processes.
    ///
    /// Files, byte buffers and erased writers always use ANSI sequences,
    /// including if the erased writer wraps a native Windows console. On ANSI
    /// streams, requested colors are reset to terminal defaults, not to
    /// unknown previous colors; omitted colors and effects aren't reset.
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize>;
}

impl<T: WinconStream + ?Sized> WinconStream for &mut T {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        (**self).write_colored(fg, bg, data)
    }
}

impl<T: WinconStream + ?Sized> WinconStream for Box<T> {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        (**self).write_colored(fg, bg, data)
    }
}

impl WinconStream for dyn std::io::Write + '_ {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for dyn std::io::Write + Send + '_ {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for dyn std::io::Write + Sync + '_ {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for dyn std::io::Write + Send + Sync + '_ {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for std::fs::File {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for Vec<u8> {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        crate::ansi::write_colored(self, fg, bg, data)
    }
}

impl WinconStream for std::io::Stdout {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        // Ensure exclusive access
        self.lock().write_colored(fg, bg, data)
    }
}

impl WinconStream for std::io::Stderr {
    fn write_colored(
        &mut self,
        fg: Option<anstyle::AnsiColor>,
        bg: Option<anstyle::AnsiColor>,
        data: &[u8],
    ) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        // Ensure exclusive access
        self.lock().write_colored(fg, bg, data)
    }
}

#[cfg(not(windows))]
mod platform {
    impl super::WinconStream for std::io::StdoutLock<'_> {
        fn write_colored(
            &mut self,
            fg: Option<anstyle::AnsiColor>,
            bg: Option<anstyle::AnsiColor>,
            data: &[u8],
        ) -> std::io::Result<usize> {
            crate::ansi::write_colored(self, fg, bg, data)
        }
    }

    impl super::WinconStream for std::io::StderrLock<'_> {
        fn write_colored(
            &mut self,
            fg: Option<anstyle::AnsiColor>,
            bg: Option<anstyle::AnsiColor>,
            data: &[u8],
        ) -> std::io::Result<usize> {
            crate::ansi::write_colored(self, fg, bg, data)
        }
    }
}

#[cfg(windows)]
mod platform {
    impl super::WinconStream for std::io::StdoutLock<'_> {
        fn write_colored(
            &mut self,
            fg: Option<anstyle::AnsiColor>,
            bg: Option<anstyle::AnsiColor>,
            data: &[u8],
        ) -> std::io::Result<usize> {
            crate::windows::write_colored(self, fg, bg, data)
        }
    }

    impl super::WinconStream for std::io::StderrLock<'_> {
        fn write_colored(
            &mut self,
            fg: Option<anstyle::AnsiColor>,
            bg: Option<anstyle::AnsiColor>,
            data: &[u8],
        ) -> std::io::Result<usize> {
            crate::windows::write_colored(self, fg, bg, data)
        }
    }
}

pub(crate) fn finish_write(
    write: std::io::Result<usize>,
    cleanup: std::io::Result<()>,
) -> std::io::Result<usize> {
    match write {
        Ok(0) => cleanup.map(|()| 0),
        _ => write,
    }
}

#[cfg(test)]
mod tests {
    use super::WinconStream;
    use std::io::Write;

    fn borrowed(w: &mut (dyn Write + '_)) {
        assert_eq!(w.write_colored(None, None, b"a").unwrap(), 1);
    }

    fn borrowed_send(w: &mut (dyn Write + Send + '_)) {
        assert_eq!(w.write_colored(None, None, b"b").unwrap(), 1);
    }

    fn borrowed_sync(w: &mut (dyn Write + Sync + '_)) {
        assert_eq!(w.write_colored(None, None, b"c").unwrap(), 1);
    }

    fn borrowed_send_sync(w: &mut (dyn Write + Send + Sync + '_)) {
        assert_eq!(w.write_colored(None, None, b"d").unwrap(), 1);
    }

    #[test]
    fn borrowed_and_boxed_nonstatic_trait_objects() {
        let mut bytes = Vec::new();
        borrowed(&mut &mut bytes);
        borrowed_send(&mut &mut bytes);
        borrowed_sync(&mut &mut bytes);
        borrowed_send_sync(&mut &mut bytes);

        fn boxed<W: WinconStream>(mut w: W) {
            assert_eq!(w.write_colored(None, None, b"e").unwrap(), 1);
        }
        boxed(Box::new(&mut bytes) as Box<dyn Write + '_>);
        boxed(Box::new(&mut bytes) as Box<dyn Write + Send + '_>);
        boxed(Box::new(&mut bytes) as Box<dyn Write + Sync + '_>);
        boxed(Box::new(&mut bytes) as Box<dyn Write + Send + Sync + '_>);
        assert_eq!(bytes, b"abcdeeee");
    }
}

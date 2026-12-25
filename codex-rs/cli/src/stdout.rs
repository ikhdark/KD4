//! Owns printing to stdout when the reader may have closed the pipe.

/// Like `println!`, but returns the write error instead of panicking. A reader
/// such as `head` closing the pipe early is not a failure (see `write_plugin_list`).
macro_rules! out_println {
    () => {
        $crate::write_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::write_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Like `print!`, with the same closed-pipe handling as `out_println!`.
macro_rules! out_print {
    ($($arg:tt)*) => {
        $crate::write_stdout(format_args!($($arg)*))
    };
}

pub(super) fn write_stdout(args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    use std::io::Write as _;
    write_stdout_with(|stdout| stdout.write_fmt(args))
}

pub(super) fn write_stdout_with(
    write: impl FnOnce(&mut std::io::StdoutLock<'_>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    match write(&mut stdout).and_then(|()| stdout.flush()) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

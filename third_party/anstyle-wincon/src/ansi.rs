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

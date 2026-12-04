//! ANSI escape sequence sanitization to prevent terminal injection attacks.

use std::fmt::{self, Write};

/// A wrapper that conditionally escapes ANSI sequences when formatted.
pub(super) struct EscapeGuard<T> {
    pub(super) value: T,
    pub(super) sanitize: bool,
}

impl<T> EscapeGuard<T> {
    pub(super) fn new(value: T, sanitize: bool) -> Self {
        Self { value, sanitize }
    }
}

/// Helper struct that escapes ANSI sequences as characters are written
struct EscapingWriter<W> {
    inner: W,
}

impl<W: fmt::Write> fmt::Write for EscapingWriter<W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Forward whole safe runs. Scan characters, not UTF-8 continuation
        // bytes, to distinguish C1 controls from ordinary Unicode text.
        let mut start = 0;
        for (offset, ch) in s.char_indices() {
            let escaped = match ch {
                '\x1b' => "\\x1b", // ESC
                '\x07' => "\\x07", // BEL
                '\x08' => "\\x08", // BS
                '\x0c' => "\\x0c", // FF
                '\x7f' => "\\x7f", // DEL
                '\u{80}'..='\u{9f}' => "",
                _ => continue,
            };

            if start < offset {
                self.inner.write_str(&s[start..offset])?;
            }
            if escaped.is_empty() {
                write!(self.inner, "\\u{{{:x}}}", ch as u32)?;
            } else {
                self.inner.write_str(escaped)?;
            }
            start = offset + ch.len_utf8();
        }
        if start < s.len() {
            self.inner.write_str(&s[start..])?;
        }
        Ok(())
    }
}

impl<T: fmt::Debug> fmt::Debug for EscapeGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.sanitize {
            let mut escaping_writer = EscapingWriter { inner: f };
            write!(escaping_writer, "{:?}", self.value)
        } else {
            write!(f, "{:?}", self.value)
        }
    }
}

impl<T: fmt::Display> fmt::Display for EscapeGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.sanitize {
            let mut escaping_writer = EscapingWriter { inner: f };
            write!(escaping_writer, "{}", self.value)
        } else {
            write!(f, "{}", self.value)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    #[derive(Default)]
    struct CountWrites {
        calls: usize,
        output: String,
    }

    impl fmt::Write for CountWrites {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.calls += 1;
            self.output.push_str(text);
            Ok(())
        }
    }

    #[test]
    fn fmt_audit_sanitizer_bulk_forwards_safe_unicode_runs() {
        let mut writer = EscapingWriter {
            inner: CountWrites::default(),
        };
        for fragment in ["a".repeat(4096), "éþ∞".repeat(4096)] {
            let before = writer.inner.calls;
            writer.write_str(&fragment).unwrap();
            assert_eq!(writer.inner.calls - before, 1);
            assert!(writer.inner.output.ends_with(&fragment));
        }

        writer.inner.output.clear();
        writer
            .write_str("é\x1b\x07\x08\x0c\x7f\u{80}\u{9f}ß")
            .unwrap();
        assert_eq!(writer.inner.output, r"é\x1b\x07\x08\x0c\x7f\u{80}\u{9f}ß");
    }
}

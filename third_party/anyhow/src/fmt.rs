use crate::chain::Chain;
use crate::context::Quoted;
use crate::error::ErrorImpl;
use crate::ptr::Ref;
use core::fmt::{self, Debug, Write};

impl ErrorImpl {
    pub(crate) unsafe fn display(this: Ref<Self>, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}", unsafe { Self::error(this) })?;

        if f.alternate() {
            let chain = unsafe { Self::chain(this) };
            for cause in chain.skip(1) {
                write!(f, ": {}", cause)?;
            }
        }

        Ok(())
    }

    pub(crate) unsafe fn debug(this: Ref<Self>, f: &mut fmt::Formatter) -> fmt::Result {
        let error = unsafe { Self::error(this) };

        if f.alternate() {
            // Ordinary pretty output nests the formatters. It also emits
            // quadratic indentation for deep chains. Preserve that output
            // for ordinary errors and show a bounded summary for deep ones.
            const MAX_NESTED_CONTEXTS: usize = 64;
            if let Some((depth, leaf)) = unsafe { Self::deep_context(this, MAX_NESTED_CONTEXTS) } {
                return f
                    .debug_struct("Error")
                    .field("context", &Quoted(error))
                    .field("omitted_contexts", &(depth - 1))
                    .field("source", &leaf)
                    .finish();
            }
            return Debug::fmt(error, f);
        }

        write!(f, "{}", error)?;

        let mut causes = Chain::new(error);
        causes.next(); // Displayed above.
        if let Some(first) = causes.next() {
            write!(f, "\n\nCaused by:")?;
            let second = causes.next();
            let multiple = second.is_some();
            for (n, error) in core::iter::once(first).chain(second).chain(causes).enumerate() {
                writeln!(f)?;
                let mut indented = Indented {
                    inner: f,
                    number: if multiple { Some(n) } else { None },
                    started: false,
                };
                write!(indented, "{}", error)?;
            }
        }

        #[cfg(feature = "std")]
        {
            use alloc::string::ToString;
            use std::backtrace::BacktraceStatus;

            let backtrace = unsafe { Self::backtrace(this) };
            if let BacktraceStatus::Captured = backtrace.status() {
                let mut backtrace = backtrace.to_string();
                write!(f, "\n\n")?;
                if backtrace.starts_with("stack backtrace:") {
                    // Capitalize to match "Caused by:"
                    backtrace.replace_range(0..1, "S");
                } else {
                    // "stack backtrace:" prefix was removed in
                    // https://github.com/rust-lang/backtrace-rs/pull/286
                    writeln!(f, "Stack backtrace:")?;
                }
                backtrace.truncate(backtrace.trim_end().len());
                write!(f, "{}", backtrace)?;
            }
        }

        Ok(())
    }
}

struct Indented<'a, D> {
    inner: &'a mut D,
    number: Option<usize>,
    started: bool,
}

impl<T> Write for Indented<'_, T>
where
    T: Write,
{
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for (i, line) in s.split('\n').enumerate() {
            if !self.started {
                self.started = true;
                match self.number {
                    Some(number) => write!(self.inner, "{: >5}: ", number)?,
                    None => self.inner.write_str("    ")?,
                }
            } else if i > 0 {
                self.inner.write_char('\n')?;
                if let Some(mut number) = self.number {
                    self.inner.write_str("       ")?;
                    while number >= 100_000 {
                        self.inner.write_char(' ')?;
                        number /= 10;
                    }
                } else {
                    self.inner.write_str("    ")?;
                }
            }

            self.inner.write_str(line)?;
        }

        Ok(())
    }
}

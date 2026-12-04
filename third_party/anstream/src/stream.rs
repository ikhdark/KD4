//! Higher-level traits to describe writeable streams

/// Required functionality for underlying [`std::io::Write`] for adaptation
///
/// Windows support uses the underlying handle when one is available. A
/// type-erased `dyn Write` is supported, including borrowed writers, but does
/// not expose the concrete writer's terminal handle.
pub trait RawStream: std::io::Write + IsTerminal + private::Sealed {}

#[cfg(windows)]
pub(crate) fn output_handle(
    stream: &(impl RawStream + ?Sized),
) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
    stream.output_handle()
}

impl<T: RawStream + ?Sized> RawStream for &mut T {}
impl<T: RawStream + ?Sized> RawStream for Box<T> {}

impl RawStream for std::io::Stdout {}

impl RawStream for std::io::StdoutLock<'_> {}

impl RawStream for std::io::Stderr {}

impl RawStream for std::io::StderrLock<'_> {}

impl RawStream for dyn std::io::Write + '_ {}
impl RawStream for dyn std::io::Write + Send + '_ {}
impl RawStream for dyn std::io::Write + Send + Sync + '_ {}

impl RawStream for Vec<u8> {}

impl RawStream for std::fs::File {}

#[allow(deprecated)]
impl RawStream for crate::Buffer {}

/// Trait to determine if a descriptor/handle refers to a terminal/tty.
pub trait IsTerminal: private::Sealed {
    /// Returns `true` if the descriptor/handle refers to a terminal/tty.
    fn is_terminal(&self) -> bool;
}

impl<T: IsTerminal + ?Sized> IsTerminal for &T {
    #[inline]
    fn is_terminal(&self) -> bool {
        (**self).is_terminal()
    }
}

impl<T: IsTerminal + ?Sized> IsTerminal for &mut T {
    #[inline]
    fn is_terminal(&self) -> bool {
        (**self).is_terminal()
    }
}

impl<T: IsTerminal + ?Sized> IsTerminal for Box<T> {
    #[inline]
    fn is_terminal(&self) -> bool {
        (**self).is_terminal()
    }
}

impl IsTerminal for std::io::Stdout {
    #[inline]
    fn is_terminal(&self) -> bool {
        is_terminal_polyfill::IsTerminal::is_terminal(self)
    }
}

impl IsTerminal for std::io::StdoutLock<'_> {
    #[inline]
    fn is_terminal(&self) -> bool {
        is_terminal_polyfill::IsTerminal::is_terminal(self)
    }
}

impl IsTerminal for std::io::Stderr {
    #[inline]
    fn is_terminal(&self) -> bool {
        is_terminal_polyfill::IsTerminal::is_terminal(self)
    }
}

impl IsTerminal for std::io::StderrLock<'_> {
    #[inline]
    fn is_terminal(&self) -> bool {
        is_terminal_polyfill::IsTerminal::is_terminal(self)
    }
}

impl IsTerminal for dyn std::io::Write + '_ {
    #[inline]
    fn is_terminal(&self) -> bool {
        false
    }
}

impl IsTerminal for dyn std::io::Write + Send + '_ {
    #[inline]
    fn is_terminal(&self) -> bool {
        false
    }
}

impl IsTerminal for dyn std::io::Write + Send + Sync + '_ {
    #[inline]
    fn is_terminal(&self) -> bool {
        false
    }
}

impl IsTerminal for Vec<u8> {
    #[inline]
    fn is_terminal(&self) -> bool {
        false
    }
}

impl IsTerminal for std::fs::File {
    #[inline]
    fn is_terminal(&self) -> bool {
        is_terminal_polyfill::IsTerminal::is_terminal(self)
    }
}

#[allow(deprecated)]
impl IsTerminal for crate::Buffer {
    #[inline]
    fn is_terminal(&self) -> bool {
        false
    }
}

/// Lock a stream
pub trait AsLockedWrite: private::Sealed {
    /// Locked writer type
    type Write<'w>: RawStream + 'w
    where
        Self: 'w;

    /// Lock a stream
    fn as_locked_write(&mut self) -> Self::Write<'_>;
}

impl<T: AsLockedWrite + ?Sized> AsLockedWrite for &mut T {
    type Write<'w>
        = T::Write<'w>
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        (**self).as_locked_write()
    }
}

impl<T: AsLockedWrite + ?Sized> AsLockedWrite for Box<T> {
    type Write<'w>
        = T::Write<'w>
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        (**self).as_locked_write()
    }
}

impl AsLockedWrite for std::io::Stdout {
    type Write<'w> = std::io::StdoutLock<'w>;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self.lock()
    }
}

impl AsLockedWrite for std::io::StdoutLock<'_> {
    type Write<'w>
        = &'w mut Self
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for std::io::Stderr {
    type Write<'w> = std::io::StderrLock<'w>;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self.lock()
    }
}

impl AsLockedWrite for std::io::StderrLock<'_> {
    type Write<'w>
        = &'w mut Self
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for dyn std::io::Write + '_ {
    type Write<'w>
        = &'w mut Self
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for dyn std::io::Write + Send + '_ {
    type Write<'w>
        = &'w mut Self
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for dyn std::io::Write + Send + Sync + '_ {
    type Write<'w>
        = &'w mut Self
    where
        Self: 'w;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for Vec<u8> {
    type Write<'w> = &'w mut Self;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

impl AsLockedWrite for std::fs::File {
    type Write<'w> = &'w mut Self;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

#[allow(deprecated)]
impl AsLockedWrite for crate::Buffer {
    type Write<'w> = &'w mut Self;

    #[inline]
    fn as_locked_write(&mut self) -> Self::Write<'_> {
        self
    }
}

mod private {
    #[cfg(windows)]
    use std::os::windows::io::{AsHandle, BorrowedHandle};

    #[allow(unnameable_types)]
    pub trait Sealed {
        #[cfg(windows)]
        fn output_handle(&self) -> Option<BorrowedHandle<'_>> {
            None
        }
    }

    macro_rules! forward_handle {
        () => {
            #[cfg(windows)]
            fn output_handle(&self) -> Option<BorrowedHandle<'_>> {
                (**self).output_handle()
            }
        };
    }

    impl<T: Sealed + ?Sized> Sealed for &T {
        forward_handle!();
    }
    impl<T: Sealed + ?Sized> Sealed for &mut T {
        forward_handle!();
    }
    impl<T: Sealed + ?Sized> Sealed for Box<T> {
        forward_handle!();
    }

    macro_rules! impl_handle {
        ($($ty:ty),+) => {
            $(
                impl Sealed for $ty {
                    #[cfg(windows)]
                    fn output_handle(&self) -> Option<BorrowedHandle<'_>> {
                        Some(self.as_handle())
                    }
                }
            )+
        };
    }

    impl_handle!(
        std::io::Stdout,
        std::io::StdoutLock<'_>,
        std::io::Stderr,
        std::io::StderrLock<'_>,
        std::fs::File
    );

    impl Sealed for dyn std::io::Write + '_ {}
    impl Sealed for dyn std::io::Write + Send + '_ {}
    impl Sealed for dyn std::io::Write + Send + Sync + '_ {}

    impl Sealed for Vec<u8> {}

    #[allow(deprecated)]
    impl Sealed for crate::Buffer {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_raw_stream<T: RawStream>()
    where
        crate::AutoStream<T>: std::io::Write,
    {
    }

    fn adapt_borrowed<'a>(raw: &mut (dyn std::io::Write + 'a)) {
        use std::io::Write as _;
        crate::AutoStream::always_ansi(raw)
            .write_all(b"text")
            .unwrap();
    }

    #[allow(dead_code)]
    fn adapt_locks<'a>(stdout: std::io::StdoutLock<'a>, stderr: std::io::StderrLock<'a>) {
        use std::io::Write as _;
        crate::AutoStream::always_ansi(stdout)
            .write_all(b"text")
            .unwrap();
        crate::StripStream::new(stderr).write_all(b"text").unwrap();
    }

    #[test]
    fn borrowed_trait_object() {
        let mut bytes = [0; 4];
        let mut sink = &mut bytes[..];
        adapt_borrowed(&mut sink);
        assert_eq!(&bytes, b"text");
    }

    #[test]
    fn test() {
        assert_raw_stream::<Box<dyn std::io::Write>>();
        assert_raw_stream::<Box<dyn std::io::Write + 'static>>();
        assert_raw_stream::<Box<dyn std::io::Write + Send>>();
        assert_raw_stream::<Box<dyn std::io::Write + Send + Sync>>();

        assert_raw_stream::<&mut dyn std::io::Write>();
        assert_raw_stream::<&mut (dyn std::io::Write + 'static)>();
        assert_raw_stream::<&mut (dyn std::io::Write + Send)>();
        assert_raw_stream::<&mut (dyn std::io::Write + Send + Sync)>();

        assert_raw_stream::<Vec<u8>>();
        assert_raw_stream::<&mut Vec<u8>>();

        assert_raw_stream::<std::fs::File>();
        assert_raw_stream::<&mut std::fs::File>();
    }
}

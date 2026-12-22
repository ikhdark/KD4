/*!
This module defines some macros and some light shared mutable state.

This state is responsible for keeping track of whether we should emit certain
kinds of messages to the user (such as errors) that are distinct from the
standard "debug" or "trace" log messages. This state is specifically set at
startup time when CLI arguments are parsed and then never changed.

The other state tracked here is whether ripgrep experienced an error
condition. Aside from errors associated with invalid CLI arguments, ripgrep
generally does not abort when an error occurs (e.g., if reading a file failed).
But when an error does occur, it will alter ripgrep's exit status. Thus, when
an error message is emitted via `err_message`, then a global flag is toggled
indicating that at least one error occurred. When ripgrep exits, this flag is
consulted to determine what the exit status ought to be.
*/

use std::{
    borrow::Cow,
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use bstr::{ByteSlice, ByteVec};

/// When false, "messages" will not be printed.
static MESSAGES: AtomicBool = AtomicBool::new(false);
/// When false, "messages" related to ignore rules will not be printed.
static IGNORE_MESSAGES: AtomicBool = AtomicBool::new(false);
/// Flipped to true when an error message is printed.
static ERRORED: AtomicBool = AtomicBool::new(false);

/// Like eprintln, but locks stdout to prevent interleaving lines.
///
/// This locks stdout, not stderr, even though this prints to stderr. This
/// avoids the appearance of interleaving output when stdout and stderr both
/// correspond to a tty.
#[macro_export]
macro_rules! eprintln_locked {
    ($($tt:tt)*) => {{
        {
            use std::io::Write;

            // This is a bit of an abstraction violation because we explicitly
            // lock stdout before printing to stderr. This avoids interleaving
            // lines within ripgrep because `search_parallel` uses `termcolor`,
            // which accesses the same stdout lock when writing lines.
            let stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            // Losing the diagnostic sink must not change search status.
            if write!(stderr, "rg: ").is_ok() {
                let _ = writeln!(stderr, $($tt)*);
            }
            drop(stdout);
        }
    }}
}

/// Emit a non-fatal error message, unless messages were disabled.
#[macro_export]
macro_rules! message {
    ($($tt:tt)*) => {
        if $crate::messages::messages() {
            eprintln_locked!($($tt)*);
        }
    }
}

/// Like message, but sets ripgrep's "errored" flag, which controls the exit
/// status.
#[macro_export]
macro_rules! err_message {
    ($($tt:tt)*) => {
        $crate::messages::set_errored();
        message!($($tt)*);
    }
}

/// Emit a non-fatal ignore-related error message (like a parse error), unless
/// ignore-messages were disabled.
#[macro_export]
macro_rules! ignore_message {
    ($($tt:tt)*) => {
        if $crate::messages::messages() && $crate::messages::ignore_messages() {
            eprintln_locked!($($tt)*);
        }
    }
}

/// Returns true if and only if messages should be shown.
pub(crate) fn messages() -> bool {
    MESSAGES.load(Ordering::Relaxed)
}

/// Set whether messages should be shown or not.
///
/// By default, they are not shown.
pub(crate) fn set_messages(yes: bool) {
    MESSAGES.store(yes, Ordering::Relaxed)
}

/// Returns true if and only if "ignore" related messages should be shown.
pub(crate) fn ignore_messages() -> bool {
    IGNORE_MESSAGES.load(Ordering::Relaxed)
}

/// Set whether "ignore" related messages should be shown or not.
///
/// By default, they are not shown.
///
/// Note that this is overridden if `messages` is disabled. Namely, if
/// `messages` is disabled, then "ignore" messages are never shown, regardless
/// of this setting.
pub(crate) fn set_ignore_messages(yes: bool) {
    IGNORE_MESSAGES.store(yes, Ordering::Relaxed)
}

/// Returns true if and only if ripgrep came across a non-fatal error.
pub(crate) fn errored() -> bool {
    ERRORED.load(Ordering::Relaxed)
}

/// Indicate that ripgrep has come across a non-fatal error.
///
/// Callers should not use this directly. Instead, it is called automatically
/// via the `err_message` macro.
pub(crate) fn set_errored() {
    ERRORED.store(true, Ordering::Relaxed);
}

/// The walker returns parent/global ignore diagnostics as errors and
/// directory-local ones on the entry itself. Apply the same rule to both
/// and to explicit ignore files. Only malformed rules are suppressible;
/// failed reads, matcher setup and traversal errors affect search status.
pub(crate) fn walk_error(err: ignore::Error) {
    use ignore::Error;

    fn malformed_rule(err: &Error) -> bool {
        match err {
            Error::WithPath { err, .. } | Error::WithDepth { err, .. } => {
                malformed_rule(err)
            }
            Error::WithLineNumber { err, .. } => {
                malformed_rule(err)
                    || err.io_error().is_some_and(|io| {
                        io.kind() == std::io::ErrorKind::InvalidData
                            && !err.is_ignore_reader_failure()
                    })
            }
            Error::Glob { glob: Some(_), .. } => true,
            _ => false,
        }
    }

    if let Error::Partial(errors) = err {
        for error in errors {
            walk_error(error);
        }
    } else if malformed_rule(&err) {
        ignore_message!("{}", stderr_error(err));
    } else {
        err_message!("{}", stderr_error(err));
    }
}

/// Return `path` with control characters replaced if stderr is a terminal.
pub(crate) fn stderr_path(path: &Path) -> Cow<'_, Path> {
    if !std::io::stderr().is_terminal() {
        return Cow::Borrowed(path);
    }
    escape_path(path)
}

/// Replace control characters in the paths of `err` if stderr is a terminal.
pub(crate) fn stderr_error(err: ignore::Error) -> ignore::Error {
    if !std::io::stderr().is_terminal() {
        return err;
    }
    escape_error(err)
}

/// Replace control characters in `path` with U+FFFD.
fn escape_path(path: &Path) -> Cow<'_, Path> {
    let bytes = Vec::from_path_lossy(path);
    match grep::printer::replace_controls(&bytes) {
        Cow::Borrowed(_) => Cow::Borrowed(path),
        Cow::Owned(out) => Cow::Owned(out.to_path_lossy().into_owned()),
    }
}

/// Replace control characters in the paths of `err` with U+FFFD.
fn escape_error(err: ignore::Error) -> ignore::Error {
    use ignore::Error;

    let fix = |path: PathBuf| escape_path(&path).into_owned();
    let fix_err = |err: Box<Error>| Box::new(escape_error(*err));
    match err {
        Error::Partial(errs) => {
            Error::Partial(errs.into_iter().map(escape_error).collect())
        }
        Error::WithLineNumber { line, err } => {
            Error::WithLineNumber { line, err: fix_err(err) }
        }
        Error::WithPath { path, err } => {
            Error::WithPath { path: fix(path), err: fix_err(err) }
        }
        Error::WithDepth { depth, err } => {
            Error::WithDepth { depth, err: fix_err(err) }
        }
        Error::Loop { ancestor, child } => {
            Error::Loop { ancestor: fix(ancestor), child: fix(child) }
        }
        err => err,
    }
}


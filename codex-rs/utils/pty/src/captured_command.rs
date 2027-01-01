//! Owns running one short helper command to its end: the policy a caller names, and how a run can fail.
//!
//! Output goes to temporary files, never to pipes: a pipe reader can outlive
//! cancellation, and a descendant can hold the write end open after its root exits.

use std::io;
use std::process::ExitStatus;
use std::time::Duration;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::WINDOWS_CREATE_SUSPENDED;

mod blocking;
mod output;
mod supervised;

pub use blocking::BlockingRun;
pub use blocking::run_blocking;
pub use output::CapturedOutput;
pub use output::CapturedStream;
pub use supervised::run_supervised;

/// What one caller allows its helper commands.
#[derive(Clone, Copy)]
pub struct CapturePolicy {
    /// Stdout bytes the command may write before its tree is ended.
    pub stdout_limit: u64,
    /// The same for stderr; `None` discards stderr.
    pub stderr_limit: Option<u64>,
    pub admission: HelperAdmission,
    pub console: HelperConsole,
    pub descendants: HelperDescendants,
}

/// How a helper counts against the process-wide limit of managed roots.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HelperAdmission {
    /// Take a slot. At the limit a blocking run is refused; a supervised run
    /// asks other owners to release one and waits.
    Counted,
    /// Run without a slot: a short probe that must work at the limit too.
    Uncounted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HelperConsole {
    /// Use the console of this process.
    Shared,
    /// Never show a console window (`CREATE_NO_WINDOW`).
    Hidden,
}

/// What happens to processes the helper started once its root has exited.
/// Every failed run ends the whole tree.
#[derive(Clone, Copy)]
pub enum HelperDescendants {
    End,
    /// They may live on when the predicate accepts the exit status.
    OutliveExit(fn(ExitStatus) -> bool),
}

impl HelperConsole {
    /// Every helper starts suspended, so that it is in its Job before it runs.
    fn creation_flags(self) -> u32 {
        WINDOWS_CREATE_SUSPENDED
            | match self {
                Self::Shared => 0,
                Self::Hidden => CREATE_NO_WINDOW,
            }
    }
}

impl HelperDescendants {
    fn outlive(self, status: ExitStatus) -> bool {
        match self {
            Self::End => false,
            Self::OutliveExit(accepts) => accepts(status),
        }
    }
}

/// Why a run has no usable output. `Display` is the plain cause; callers add
/// what they ran.
#[derive(Debug)]
pub enum CaptureFailure {
    /// The temporary files or the input could not be prepared.
    Prepare(io::Error),
    /// The Job was refused, or the child could not be attached to it.
    Contain(io::Error),
    Spawn(io::Error),
    Inspect(CapturedStream, io::Error),
    Poll(io::Error),
    Read(CapturedStream, io::Error),
    /// The descendants of a finished command could not be released.
    Release(io::Error),
    Cancelled,
    TimedOut {
        /// The time the command was given, counted from its start.
        after: Duration,
        /// `None` when time ran out before the command started.
        captured: Option<CapturedOutput>,
    },
    LimitExceeded {
        stream: CapturedStream,
        /// Bytes the stream held when it was found too long.
        extent: u64,
        limit: u64,
        /// Set when the command had already exited.
        status: Option<ExitStatus>,
        captured: CapturedOutput,
    },
    /// The caller had no room for the output, although it was within its limit.
    OutputRefused,
}

impl std::fmt::Display for CaptureFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare(error)
            | Self::Contain(error)
            | Self::Spawn(error)
            | Self::Inspect(_, error)
            | Self::Poll(error)
            | Self::Read(_, error)
            | Self::Release(error) => error.fmt(f),
            Self::Cancelled => f.write_str("command cancelled"),
            Self::TimedOut { after, .. } => write!(f, "command timed out after {} ms", after.as_millis()),
            Self::LimitExceeded { stream, extent, limit, .. } => {
                write!(f, "command {stream} is {extent} bytes, exceeding the {limit}-byte limit")
            }
            Self::OutputRefused => f.write_str("command output was refused by its caller"),
        }
    }
}

impl std::error::Error for CaptureFailure {}

impl From<CaptureFailure> for io::Error {
    fn from(failure: CaptureFailure) -> Self {
        let kind = match failure {
            CaptureFailure::Prepare(error)
            | CaptureFailure::Contain(error)
            | CaptureFailure::Spawn(error)
            | CaptureFailure::Inspect(_, error)
            | CaptureFailure::Poll(error)
            | CaptureFailure::Read(_, error)
            | CaptureFailure::Release(error) => return error,
            CaptureFailure::Cancelled => io::ErrorKind::Interrupted,
            CaptureFailure::TimedOut { .. } => io::ErrorKind::TimedOut,
            CaptureFailure::LimitExceeded { .. } | CaptureFailure::OutputRefused => {
                io::ErrorKind::InvalidData
            }
        };
        Self::new(kind, failure.to_string())
    }
}
//! Owns the temporary files that hold a helper's output, their limits and reading them back.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;

use tempfile::NamedTempFile;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

use super::CaptureFailure;
use super::CapturePolicy;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CapturedStream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for CapturedStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        })
    }
}

/// The output files of one run. After a failure they still hold what was written.
#[derive(Debug)]
pub struct CapturedOutput {
    stdout: CaptureFile,
    stderr: Option<CaptureFile>,
}

/// Stream lengths that were found within their limits.
pub(super) struct Extents {
    pub(super) stdout: u64,
    stderr: u64,
}

impl CapturedOutput {
    pub(super) fn create(policy: &CapturePolicy) -> io::Result<Self> {
        Ok(Self {
            stdout: CaptureFile::create(policy.stdout_limit)?,
            stderr: policy.stderr_limit.map(CaptureFile::create).transpose()?,
        })
    }

    pub(super) fn redirect(&self, command: &mut Command) -> io::Result<()> {
        command.stdout(self.stdout.file.as_file().try_clone()?);
        command.stderr(match &self.stderr {
            Some(stderr) => Stdio::from(stderr.file.as_file().try_clone()?),
            None => Stdio::null(),
        });
        Ok(())
    }

    /// Check both streams. Consumes the capture so that a refusal can carry it.
    pub(super) fn within_limits(
        self,
        status: Option<ExitStatus>,
    ) -> Result<(Self, Extents), CaptureFailure> {
        let stdout = match self.stdout.checked_extent(CapturedStream::Stdout)? {
            Ok(extent) => extent,
            Err(excess) => return Err(excess.refuse(status, self)),
        };
        let stderr = match &self.stderr {
            Some(stderr) => match stderr.checked_extent(CapturedStream::Stderr)? {
                Ok(extent) => extent,
                Err(excess) => return Err(excess.refuse(status, self)),
            },
            None => 0,
        };
        Ok((self, Extents { stdout, stderr }))
    }

    /// Read exactly the checked bytes, even if a descendant keeps writing.
    pub(super) fn read(&self, status: ExitStatus, extents: &Extents) -> Result<Output, CaptureFailure> {
        let stderr = match &self.stderr {
            Some(stderr) => stderr
                .read(extents.stderr)
                .map_err(|error| CaptureFailure::Read(CapturedStream::Stderr, error))?,
            None => Vec::new(),
        };
        Ok(Output {
            status,
            stdout: self
                .stdout
                .read(extents.stdout)
                .map_err(|error| CaptureFailure::Read(CapturedStream::Stdout, error))?,
            stderr,
        })
    }

    /// The start of a stream after a failed run, no longer than its limit.
    pub fn partial(&self, stream: CapturedStream) -> io::Result<Vec<u8>> {
        let capture = match stream {
            CapturedStream::Stdout => &self.stdout,
            CapturedStream::Stderr => match &self.stderr {
                Some(stderr) => stderr,
                None => return Ok(Vec::new()),
            },
        };
        capture.read(capture.extent()?.min(capture.limit))
    }
}

/// A stream that grew past its limit.
struct Excess {
    stream: CapturedStream,
    extent: u64,
    limit: u64,
}

impl Excess {
    fn refuse(self, status: Option<ExitStatus>, captured: CapturedOutput) -> CaptureFailure {
        let Self { stream, extent, limit } = self;
        CaptureFailure::LimitExceeded { stream, extent, limit, status, captured }
    }
}

#[derive(Debug)]
struct CaptureFile {
    file: NamedTempFile,
    limit: u64,
}

impl CaptureFile {
    fn create(limit: u64) -> io::Result<Self> {
        // Windows removes the file with its last handle, also when this process
        // is killed. It stays shareable so that reading can open its own cursor.
        let file = tempfile::Builder::new().make(|path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(path)
        })?;
        Ok(Self { file, limit })
    }

    fn extent(&self) -> io::Result<u64> {
        Ok(self.file.as_file().metadata()?.len())
    }

    fn checked_extent(&self, stream: CapturedStream) -> Result<Result<u64, Excess>, CaptureFailure> {
        let extent = self
            .extent()
            .map_err(|error| CaptureFailure::Inspect(stream, error))?;
        Ok(if extent > self.limit {
            Err(Excess { stream, extent, limit: self.limit })
        } else {
            Ok(extent)
        })
    }

    /// Reopening keeps the cursor that a surviving descendant writes at.
    fn read(&self, extent: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(extent as usize);
        let file: File = self.file.reopen()?;
        file.take(extent).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != extent {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "command capture shortened",
            ));
        }
        Ok(bytes)
    }
}
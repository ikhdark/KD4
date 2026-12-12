//! Windows API support functions.

mod initial_thread;
pub(crate) use initial_thread::resume_initial_thread;

use std::{
	fmt,
	io::{Error, Result},
	os::windows::io::{
		AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle as OwnedJobHandle,
	},
	sync::Arc,
	time::Duration,
};

#[cfg(feature = "tracing")]
use tracing::{debug, instrument};
use windows::Win32::{
	Foundation::{CloseHandle, HANDLE},
	System::{
		JobObjects::{
			AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
			JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
			JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
			QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
		},
		Threading::{CREATE_SUSPENDED, PROCESS_CREATION_FLAGS},
	},
};

#[derive(Debug)]
struct OwnedHandle(HANDLE);

impl OwnedHandle {
	fn into_raw(self) -> HANDLE {
		let handle = self.0;
		std::mem::forget(self);
		handle
	}
}

impl Drop for OwnedHandle {
	fn drop(&mut self) {
		unsafe { CloseHandle(self.0) }.ok();
	}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct JobCreationFlags {
	pub flags: PROCESS_CREATION_FLAGS,
	pub resume_after_assignment: bool,
}

#[derive(Debug)]
struct IncompleteJobSetupCleanup {
	stage: &'static str,
	primary: Error,
	job_termination: Option<Error>,
	child_cleanup: Option<(&'static str, Error)>,
}

impl fmt::Display for IncompleteJobSetupCleanup {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}: {}", self.stage, self.primary)?;
		if let Some(error) = &self.job_termination {
			write!(f, "; cleanup failed to terminate job: {error}")?;
		}
		if let Some((operation, error)) = &self.child_cleanup {
			write!(f, "; cleanup failed to {operation}: {error}")?;
		}
		Ok(())
	}
}

impl std::error::Error for IncompleteJobSetupCleanup {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		Some(&self.primary)
	}
}

pub(crate) fn job_setup_error(
	stage: &'static str,
	primary: Error,
	job_termination: Option<Error>,
	child_cleanup: Option<(&'static str, Error)>,
) -> Error {
	#[cfg(feature = "tracing")]
	debug!(stage, error = %primary, "job setup failed");
	if job_termination.is_none() && child_cleanup.is_none() {
		// Preserve the original I/O error (including its raw OS code) on the usual path.
		return primary;
	}
	Error::new(
		primary.kind(),
		IncompleteJobSetupCleanup {
			stage,
			primary,
			job_termination,
			child_cleanup,
		},
	)
}

pub(crate) fn job_creation_flags(user_flags: PROCESS_CREATION_FLAGS) -> JobCreationFlags {
	JobCreationFlags {
		flags: user_flags | CREATE_SUSPENDED,
		resume_after_assignment: !user_flags.contains(CREATE_SUSPENDED),
	}
}

/// A handle to the job object of a `JobObjectChild`, shared with it.
///
/// Get one with `JobObjectChild::job_handle()`. Unlike the child, it can be cloned and sent to other
/// threads, so the job can be terminated without the child: for example while another thread waits
/// on it.
///
/// A clone keeps the job handle open and defers the job's kill-on-last-close behavior. It does not
/// prevent explicit termination or termination by another drop guard. For example, std's outer
/// `KillOnDrop` explicitly terminates the job and Tokio's native kill-on-drop can kill the leader
/// even while a clone is held.
///
/// [`AsHandle`] borrows the job's handle, to use it with other job object APIs.
#[derive(Clone, Debug)]
pub struct JobObjectHandle {
	handle: Arc<OwnedJobHandle>,
}

impl JobObjectHandle {
	/// Terminate every process in the job, without waiting for them to exit.
	///
	/// This is what `start_kill()` does on the child, but it doesn't need the child. Each process
	/// exits with `exit_code`. See [TerminateJobObject](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-terminatejobobject).
	#[cfg_attr(feature = "tracing", instrument(level = "debug"))]
	pub fn terminate(&self, exit_code: u32) -> Result<()> {
		unsafe { TerminateJobObject(HANDLE(self.handle.as_raw_handle()), exit_code) }
			.map_err(Error::other)
	}

	/// Whether every process in the job has exited.
	pub(crate) fn is_empty(&self) -> Result<bool> {
		let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
		unsafe {
			QueryInformationJobObject(
				Some(HANDLE(self.handle.as_raw_handle())),
				JobObjectBasicAccountingInformation,
				(&mut info) as *mut _ as _,
				std::mem::size_of_val(&info)
					.try_into()
					.expect("cannot safely cast to DWORD"),
				None,
			)
		}
		.map_err(Error::other)?;
		Ok(info.ActiveProcesses == 0)
	}
}

impl AsHandle for JobObjectHandle {
	fn as_handle(&self) -> BorrowedHandle<'_> {
		self.handle.as_handle()
	}
}

/// Create a JobObject and assign the child process.
#[cfg_attr(feature = "tracing", instrument(level = "debug"))]
pub(crate) fn make_job_object(
	process_handle: HANDLE,
	kill_on_drop: bool,
) -> Result<JobObjectHandle> {
	let job = OwnedHandle(unsafe { CreateJobObjectW(None, None) }.map_err(Error::other)?);
	#[cfg(feature = "tracing")]
	debug!(?job, "done CreateJobObjectW");

	if kill_on_drop {
		let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
		info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

		unsafe {
			SetInformationJobObject(
				job.0,
				JobObjectExtendedLimitInformation,
				&info as *const _ as _,
				std::mem::size_of_val(&info)
					.try_into()
					.expect("cannot safely cast to DWORD"),
			)
		}?;
		#[cfg(feature = "tracing")]
		debug!(?info, "done SetInformationJobObject(limit)");
	}

	unsafe { AssignProcessToJobObject(job.0, process_handle) }?;
	#[cfg(feature = "tracing")]
	debug!(?job, ?process_handle, "done AssignProcessToJobObject");

	Ok(JobObjectHandle {
		handle: Arc::new(unsafe { OwnedJobHandle::from_raw_handle(job.into_raw().0) }),
	})
}

/// Poll the authoritative process count instead of installing an unattended completion port.
/// Notifications can be lost, and a busy job could otherwise accumulate them even with no waiter.
pub(crate) const RECHECK_INTERVAL: Duration = Duration::from_millis(100);

#[cfg(feature = "std")]
#[cfg_attr(feature = "tracing", instrument(level = "debug"))]
pub(crate) fn wait_on_job(job: &JobObjectHandle) -> Result<()> {
	while !job.is_empty()? {
		std::thread::sleep(RECHECK_INTERVAL);
	}
	Ok(())
}

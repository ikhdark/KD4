use std::{
	io::{Error, ErrorKind, Result},
	os::windows::{
		io::{AsRawHandle, BorrowedHandle},
		process::CommandExt,
	},
	process::{Command, ExitStatus},
};

#[cfg(feature = "tracing")]
use tracing::{debug, instrument};
use windows::Win32::{Foundation::HANDLE, System::Threading::PROCESS_CREATION_FLAGS};

use crate::{
	ChildExitStatus,
	windows::{
		JobObjectHandle, job_creation_flags, job_setup_error, make_job_object, resume_initial_thread,
		wait_on_job,
	},
};

#[cfg(feature = "creation-flags")]
use super::CreationFlags;
#[cfg(feature = "kill-on-drop")]
use super::KillOnDrop;
use super::{ChildWrapper, CommandWrap, CommandWrapper};

/// Wrapper which creates a job object context for a [`Command`].
///
/// This wrapper is only available on Windows.
///
/// It creates a Windows Job Object and associates the [`Command`] to it. This behaves analogously
/// to process groups on Unix or even cgroups on Linux, with the ability to restrict resource use.
/// See [Job Objects](https://docs.microsoft.com/en-us/windows/win32/procthread/job-objects).
///
/// [`CreationFlags`] may be registered before or after [`JobObject`]; process-wrap preserves its flags
/// and distinguishes explicit suspension from the temporary suspension needed for assignment.
/// Custom spawners that start additional threads before assignment must request explicit
/// suspension and resume the primary thread themselves after `spawn` returns.
///
/// This wrapper provides a child wrapper: [`JobObjectChild`].
///
/// # Example
///
/// ```rust
/// use process_wrap::std::{CommandWrap, JobObject};
///
/// let mut command = CommandWrap::with_new("ls", |command| { command.arg("-l"); });
/// command.wrap(JobObject);
/// ```
#[derive(Clone, Copy, Debug)]
pub struct JobObject;

fn user_creation_flags(core: &CommandWrap) -> PROCESS_CREATION_FLAGS {
	#[cfg(feature = "creation-flags")]
	{
		core.get_wrap::<CreationFlags>()
			.map_or(PROCESS_CREATION_FLAGS(0), |flags| {
				PROCESS_CREATION_FLAGS(flags.0)
			})
	}
	#[cfg(not(feature = "creation-flags"))]
	{
		let _ = core;
		PROCESS_CREATION_FLAGS(0)
	}
}

fn terminate_child(child: &mut dyn ChildWrapper) -> Option<(&'static str, Error)> {
	if let Err(error) = child.start_kill() {
		return Some(("terminate child", error));
	}
	child.wait().err().map(|error| ("wait for child", error))
}

fn child_process_handle(child: &dyn ChildWrapper) -> Option<BorrowedHandle<'_>> {
	child.process_handle().or_else(|| {
		child
			.try_inner_child()
			.and_then(|child| child.process_handle())
	})
}

impl CommandWrapper for JobObject {
	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn pre_spawn(&mut self, command: &mut Command, core: &CommandWrap) -> Result<()> {
		let policy = job_creation_flags(user_creation_flags(core));
		command.creation_flags(policy.flags.0);
		Ok(())
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn wrap_child(
		&mut self,
		mut inner: Box<dyn ChildWrapper>,
		core: &CommandWrap,
	) -> Result<Box<dyn ChildWrapper>> {
		#[cfg(feature = "kill-on-drop")]
		let kill_on_drop = core.has_wrap::<KillOnDrop>();
		#[cfg(not(feature = "kill-on-drop"))]
		let kill_on_drop = false;

		let policy = job_creation_flags(user_creation_flags(core));

		#[cfg(feature = "tracing")]
		debug!(
			?kill_on_drop,
			resume_after_assignment = policy.resume_after_assignment,
			"options from other wrappers"
		);

		// Prefer the explicit capability, while preserving composition with transparent wrappers
		// written before `process_handle` was added.
		let handle = match child_process_handle(inner.as_ref()) {
			Some(handle) => HANDLE(handle.as_raw_handle()),
			None => {
				return Err(job_setup_error(
					"obtain child process handle",
					Error::new(
						ErrorKind::Unsupported,
						"child wrapper does not expose a Windows process handle",
					),
					None,
					terminate_child(&mut *inner),
				));
			}
		};

		let job = match make_job_object(handle, kill_on_drop) {
			Ok(job) => job,
			Err(error) => {
				return Err(job_setup_error(
					"create or assign job object",
					error,
					None,
					terminate_child(&mut *inner),
				));
			}
		};

		if policy.resume_after_assignment {
			if let Err(error) = resume_initial_thread(handle) {
				let job_termination = job.terminate(1).err();
				return Err(job_setup_error(
					"resume initial child thread",
					error,
					job_termination,
					terminate_child(&mut *inner),
				));
			}
		}

		Ok(Box::new(JobObjectChild::new(inner, job)))
	}
}

/// Wrapper for `Child` which waits on all processes within the job.
///
/// [`ChildWrapper::into_inner`] returns the inner child wrapper without job-wide waiting or
/// termination and drops this wrapper's job handle. Closing the last handle to a kill-on-close
/// job can terminate its processes, including the returned child. Use
/// [`Self::into_inner_with_job`] to keep ownership of the job when unwrapping.
#[derive(Debug)]
pub struct JobObjectChild {
	inner: Box<dyn ChildWrapper>,
	exit_status: ChildExitStatus,
	job: JobObjectHandle,
}

impl JobObjectChild {
	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(job)))]
	pub(crate) fn new(inner: Box<dyn ChildWrapper>, job: JobObjectHandle) -> Self {
		Self {
			inner,
			exit_status: ChildExitStatus::Running,
			job,
		}
	}

	/// Get a handle to the job object this child was assigned to.
	///
	/// Unlike the child, the handle can be cloned and used from other threads, for example to
	/// terminate the job while another thread waits on the child, and it keeps the job open after
	/// the child is dropped. See [`JobObjectHandle`].
	pub fn job_handle(&self) -> &JobObjectHandle {
		&self.job
	}

	/// Unwrap the inner child and transfer ownership of the job handle.
	///
	/// Unlike [`ChildWrapper::into_inner`], this method transfers the handle to the caller.
	/// Holding it keeps the job open and defers kill-on-last-close. Other drop guards on the
	/// child remain in effect.
	pub fn into_inner_with_job(self) -> (Box<dyn ChildWrapper>, JobObjectHandle) {
		(self.inner, self.job)
	}
}

impl ChildWrapper for JobObjectChild {
	fn inner(&self) -> &dyn ChildWrapper {
		self.inner.as_ref()
	}
	fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
		self.inner.as_mut()
	}
	fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
		let (inner, job) = self.into_inner_with_job();
		drop(job);
		inner
	}
	fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
		child_process_handle(self.inner.as_ref())
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn start_kill(&mut self) -> Result<()> {
		self.job.terminate(1)
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn wait(&mut self) -> Result<ExitStatus> {
		if let ChildExitStatus::Exited(status) = &self.exit_status {
			return Ok(*status);
		}

		// Wait for the leader first: by the time it exits, its descendants usually have too.
		let status = self.inner.wait()?;
		wait_on_job(&self.job)?;
		self.exit_status = ChildExitStatus::Exited(status);
		Ok(status)
	}

	#[cfg_attr(feature = "tracing", instrument(level = "debug", skip(self)))]
	fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
		if let ChildExitStatus::Exited(status) = &self.exit_status {
			return Ok(Some(*status));
		}

		let job_is_empty = self.job.is_empty()?;
		let Some(status) = self.inner.try_wait()? else {
			return Ok(None);
		};
		if !job_is_empty {
			return Ok(None);
		}

		self.exit_status = ChildExitStatus::Exited(status);
		Ok(Some(status))
	}
}

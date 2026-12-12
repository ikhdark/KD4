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

#[cfg(test)]
mod creation_flag_tests {
	use windows::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};

	use super::*;

	#[test]
	fn adds_suspension_without_losing_user_flags() {
		let user_flags = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
		let policy = job_creation_flags(user_flags);
		assert_eq!(policy.flags, user_flags | CREATE_SUSPENDED);
		assert!(policy.resume_after_assignment);
	}

	#[test]
	fn preserves_explicit_suspension() {
		let user_flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
		let policy = job_creation_flags(user_flags);
		assert_eq!(policy.flags, user_flags);
		assert!(!policy.resume_after_assignment);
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

#[cfg(test)]
pub(crate) mod job_tests {
	use std::{process::Command, thread};

	use windows::Win32::{
		Foundation::WAIT_OBJECT_0,
		System::Threading::{
			GetProcessId, OpenProcess, PROCESS_SYNCHRONIZE, ResumeThread, WaitForSingleObject,
		},
	};

	use super::*;

	// Use the real test executable as a short-lived Windows child and descendant. Keep the
	// descendant self-terminating even if a regression strands it.
	#[test]
	fn subprocess() {
		match std::env::var("PROCESS_WRAP_JOB_TEST_CHILD").as_deref() {
			Ok("leader") => {
				drop(command("hold").spawn().unwrap());
				std::process::exit(23);
			}
			Ok("hold") => {
				thread::sleep(Duration::from_secs(2));
				std::process::exit(29);
			}
			Ok("exit") => std::process::exit(23),
			_ => {}
		}
	}

	fn command(mode: &str) -> Command {
		let mut command = Command::new(std::env::current_exe().unwrap());
		command
			.args(["--exact", "windows::job_tests::subprocess"])
			.env("PROCESS_WRAP_JOB_TEST_CHILD", mode);
		command
	}

	#[cfg(feature = "tokio1")]
	pub(crate) fn tokio_command(mode: &str) -> tokio::process::Command {
		command(mode).into()
	}

	#[cfg(feature = "std")]
	#[test]
	fn std_job_releases_handle_on_unwrap_without_kill_on_drop() {
		use std::any::Any;

		use crate::std::{CommandWrap, JobObject, JobObjectChild};

		let mut command = CommandWrap::from(command("exit"));
		let child = command.wrap(JobObject).spawn().unwrap();
		let weak = Arc::downgrade(
			&(child.as_ref() as &dyn Any)
				.downcast_ref::<JobObjectChild>()
				.unwrap()
				.job_handle()
				.handle,
		);
		let mut child = child.into_inner();
		assert!(weak.upgrade().is_none());
		assert_eq!(child.wait().unwrap().code(), Some(23));
	}

	#[cfg(all(feature = "std", feature = "kill-on-drop"))]
	#[test]
	fn std_kill_on_drop_delegates_handle_and_terminates_job_despite_clone() {
		use std::any::Any;

		use crate::std::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		let mut command = CommandWrap::from(command("hold"));
		let child = command.wrap(JobObject).wrap(KillOnDrop).spawn().unwrap();
		let process_id =
			unsafe { GetProcessId(HANDLE(child.process_handle().unwrap().as_raw_handle())) };
		assert_eq!(process_id, child.id());
		let inner = (child.inner() as &dyn Any)
			.downcast_ref::<JobObjectChild>()
			.unwrap();
		let job = inner.job_handle().clone();
		let process =
			OwnedHandle(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process_id) }.unwrap());
		drop(child);
		assert_eq!(wait_result(process.0), WAIT_OBJECT_0);
		assert!(job.is_empty().unwrap());
	}

	#[cfg(all(feature = "std", feature = "kill-on-drop"))]
	#[test]
	fn std_live_legacy_unwrap_releases_job_owner() {
		use std::any::Any;

		use crate::std::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		let mut command = CommandWrap::from(command("hold"));
		let child = command.wrap(KillOnDrop).wrap(JobObject).spawn().unwrap();
		let job = (child.as_ref() as &dyn Any)
			.downcast_ref::<JobObjectChild>()
			.unwrap()
			.job_handle();
		assert!(!job.is_empty().unwrap());
		let weak = Arc::downgrade(&job.handle);

		let mut inner = child.into_inner();
		assert!(
			weak.upgrade().is_none(),
			"legacy unwrap retained the job owner"
		);
		let process = HANDLE(inner.process_handle().unwrap().as_raw_handle());
		assert_eq!(wait_result(process), WAIT_OBJECT_0);
		assert_ne!(inner.wait().unwrap().code(), Some(29));
	}

	#[cfg(all(feature = "std", feature = "kill-on-drop"))]
	#[test]
	fn std_live_job_transfers_owner_and_finished_job_releases_it() {
		use std::any::Any;

		use crate::std::{ChildWrapper, CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		let mut command = CommandWrap::from(command("hold"));
		let child = command.wrap(KillOnDrop).wrap(JobObject).spawn().unwrap();
		let child = (child as Box<dyn Any>)
			.downcast::<JobObjectChild>()
			.unwrap();
		let (mut inner, job) = child.into_inner_with_job();
		assert!(inner.try_wait().unwrap().is_none());
		assert!(!job.is_empty().unwrap());
		drop(job);
		assert_ne!(inner.wait().unwrap().code(), Some(29));

		let mut command = CommandWrap::from(self::command("exit"));
		let mut child = command.wrap(KillOnDrop).wrap(JobObject).spawn().unwrap();
		assert_eq!(child.wait().unwrap().code(), Some(23));
		let child = (child as Box<dyn Any>)
			.downcast::<JobObjectChild>()
			.unwrap();
		let weak = Arc::downgrade(&child.job_handle().handle);
		let mut inner = child.into_inner();
		assert!(weak.upgrade().is_none());
		assert_eq!(inner.wait().unwrap().code(), Some(23));
	}

	#[cfg(all(feature = "std", feature = "creation-flags"))]
	#[test]
	fn std_job_honors_explicit_suspension_in_both_wrapper_orders() {
		use crate::std::{CommandWrap, CreationFlags, JobObject};
		use windows::Win32::System::Threading::CREATE_NO_WINDOW;

		for job_first in [false, true] {
			let mut command = CommandWrap::from(command("exit"));
			let flags = CreationFlags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0);
			if job_first {
				command.wrap(JobObject).wrap(flags);
			} else {
				command.wrap(flags).wrap(JobObject);
			}
			let mut child = command.spawn().unwrap();
			assert_eq!(
				unsafe {
					WaitForSingleObject(HANDLE(child.process_handle().unwrap().as_raw_handle()), 35)
				},
				windows::Win32::Foundation::WAIT_TIMEOUT
			);
			child.start_kill().unwrap();
			assert_ne!(child.wait().unwrap().code(), Some(23));
		}
	}

	#[cfg(feature = "std")]
	#[test]
	fn std_job_setup_failure_terminates_a_child_that_was_not_suspended() {
		use std::os::windows::process::CommandExt;

		use crate::std::{CommandWrap, JobObject};

		let mut command = CommandWrap::from(command("hold"));
		let mut process = None;
		let error = command
			.wrap(JobObject)
			.spawn_with(|command| {
				// Custom spawner violates temporary suspension; JobObject must unwind the spawn.
				let child = command.creation_flags(0).spawn()?;
				process = Some(OwnedHandle(unsafe {
					OpenProcess(PROCESS_SYNCHRONIZE, false, child.id())
				}?));
				Ok(child)
			})
			.unwrap_err();
		assert!(
			error.to_string().contains("not suspended")
				|| error.kind() == std::io::ErrorKind::Unsupported,
			"{error}"
		);
		assert_eq!(wait_result(process.unwrap().0), WAIT_OBJECT_0);
	}

	#[cfg(all(feature = "tokio1", feature = "kill-on-drop"))]
	#[test]
	fn tokio_live_legacy_unwrap_releases_job_owner() {
		use std::any::Any;

		use crate::tokio::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(async {
				let mut command = CommandWrap::from(tokio_command("hold"));
				let child = command.wrap(KillOnDrop).wrap(JobObject).spawn().unwrap();
				let job = (child.as_ref() as &dyn Any)
					.downcast_ref::<JobObjectChild>()
					.unwrap()
					.job_handle();
				assert!(!job.is_empty().unwrap());
				let weak = Arc::downgrade(&job.handle);

				let mut inner = child.into_inner();
				assert!(
					weak.upgrade().is_none(),
					"legacy unwrap retained the job owner"
				);
				let process = HANDLE(inner.process_handle().unwrap().as_raw_handle());
				assert_eq!(wait_result(process), WAIT_OBJECT_0);
				assert_ne!(inner.wait().await.unwrap().code(), Some(29));
			});
	}

	#[cfg(all(feature = "tokio1", feature = "kill-on-drop"))]
	#[test]
	fn tokio_live_job_transfers_owner() {
		use std::any::Any;

		use crate::tokio::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(async {
				let mut command = CommandWrap::from(tokio_command("hold"));
				let child = command.wrap(KillOnDrop).wrap(JobObject).spawn().unwrap();
				let child = (child as Box<dyn Any>)
					.downcast::<JobObjectChild>()
					.unwrap();
				let weak = Arc::downgrade(&child.job_handle().handle);

				let (mut inner, job) = child.into_inner_with_job();
				assert!(inner.try_wait().unwrap().is_none());
				assert!(!job.is_empty().unwrap());
				drop(job);
				assert!(weak.upgrade().is_none());
				let process = HANDLE(inner.process_handle().unwrap().as_raw_handle());
				assert_eq!(wait_result(process), WAIT_OBJECT_0);
				assert_ne!(inner.wait().await.unwrap().code(), Some(29));
			});
	}

	#[cfg(all(feature = "tokio1", feature = "kill-on-drop"))]
	#[test]
	fn tokio_native_kill_on_drop_terminates_leader_despite_job_clone() {
		use std::any::Any;

		use crate::tokio::{CommandWrap, JobObject, JobObjectChild, KillOnDrop};

		tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap()
			.block_on(async {
				let mut command = CommandWrap::from(tokio_command("hold"));
				let child = command.wrap(JobObject).wrap(KillOnDrop).spawn().unwrap();
				let process = OwnedHandle(
					unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, child.id().unwrap()) }
						.unwrap(),
				);
				let job = (child.as_ref() as &dyn Any)
					.downcast_ref::<JobObjectChild>()
					.unwrap()
					.job_handle()
					.clone();
				drop(child);
				assert_eq!(wait_result(process.0), WAIT_OBJECT_0);
				assert!(job.is_empty().unwrap());
			});
	}

	#[test]
	fn automatic_resume_releases_only_one_initial_suspension() {
		use std::os::windows::ffi::OsStrExt;

		use windows::{
			Win32::System::Threading::{
				CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW, SuspendThread, TerminateProcess,
			},
			core::{PCWSTR, PWSTR},
		};

		struct TestProcess(OwnedHandle);
		impl Drop for TestProcess {
			fn drop(&mut self) {
				let _ = unsafe { TerminateProcess(self.0.0, 1) };
			}
		}

		let executable = std::env::current_exe().unwrap();
		let executable: Vec<u16> = executable.as_os_str().encode_wide().chain([0]).collect();
		let mut command_line: Vec<u16> = "process-wrap-test --list"
			.encode_utf16()
			.chain([0])
			.collect();
		let startup = STARTUPINFOW {
			cb: std::mem::size_of::<STARTUPINFOW>() as u32,
			..Default::default()
		};
		let mut info = PROCESS_INFORMATION::default();
		unsafe {
			CreateProcessW(
				PCWSTR(executable.as_ptr()),
				Some(PWSTR(command_line.as_mut_ptr())),
				None,
				None,
				false,
				CREATE_SUSPENDED,
				None,
				PCWSTR::null(),
				&startup,
				&mut info,
			)
		}
		.unwrap();
		let _process = TestProcess(OwnedHandle(info.hProcess));
		let _thread = OwnedHandle(info.hThread);
		assert_eq!(unsafe { SuspendThread(info.hThread) }, 1);
		resume_initial_thread(info.hProcess).unwrap();
		assert_eq!(unsafe { ResumeThread(info.hThread) }, 1);
		assert_eq!(wait_result(info.hProcess), WAIT_OBJECT_0);
	}

	#[cfg(all(feature = "std", feature = "kill-on-drop"))]
	#[test]
	fn std_kill_on_drop_forwards_a_terminal_custom_process_handle() {
		use std::{
			io,
			process::{Child, ExitStatus},
		};

		use crate::std::{ChildWrapper, CommandWrap, KillOnDrop};

		#[derive(Debug)]
		struct Terminal(Child);
		impl ChildWrapper for Terminal {
			fn inner(&self) -> &dyn ChildWrapper {
				self
			}
			fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
				self
			}
			fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
				self
			}
			fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
				self.0.process_handle()
			}
			fn start_kill(&mut self) -> io::Result<()> {
				self.0.kill()
			}
			fn wait(&mut self) -> io::Result<ExitStatus> {
				self.0.wait()
			}
		}

		let mut command = CommandWrap::from(command("exit"));
		let mut child = command
			.wrap(KillOnDrop)
			.spawn_with_child(|command| Ok(Box::new(Terminal(command.spawn()?))))
			.unwrap();
		assert!(child.try_inner_child().is_none());
		assert!(child.process_handle().is_some());
		assert_eq!(child.wait().unwrap().code(), Some(23));
	}

	fn wait_result(process: HANDLE) -> windows::Win32::Foundation::WAIT_EVENT {
		unsafe { WaitForSingleObject(process, 1_000) }
	}
}

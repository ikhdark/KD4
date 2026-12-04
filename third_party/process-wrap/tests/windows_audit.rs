#![cfg(all(windows, feature = "std", feature = "tokio1"))]

use std::{
	io::{self, Write},
	os::windows::io::{AsHandle, AsRawHandle, OwnedHandle},
	process::{Child, Command, Stdio},
	sync::{Arc, Mutex, mpsc},
	time::Duration,
};

use process_wrap::{std as sync_wrap, tokio as async_wrap};
use windows::Win32::{
	Foundation::{HANDLE, WAIT_OBJECT_0},
	System::Threading::{TerminateProcess, WaitForSingleObject},
};

const SIZE: usize = 1 << 20;
const FLOOD: &str = "PROCESS_WRAP_TEST_FLOOD";
const HOLD: &str = "PROCESS_WRAP_TEST_HOLD";
const DESCENDANT: &str = "PROCESS_WRAP_TEST_DESCENDANT";

#[test]
fn child_fixture() {
	match std::env::var(FLOOD).as_deref() {
		Ok("stdout") => {
			io::stdout().write_all(&[b'x'; SIZE]).unwrap();
			io::stderr().write_all(b"stderr-complete").unwrap();
		}
		Ok("stderr") => {
			io::stderr().write_all(&[b'y'; SIZE]).unwrap();
			io::stdout().write_all(b"stdout-complete").unwrap();
		}
		_ if std::env::var_os(DESCENDANT).is_some() => {
			let mut child = fixture();
			child.env_remove(DESCENDANT).env(HOLD, "1");
			child.stdout(Stdio::null()).stderr(Stdio::null());
			drop(child.spawn().unwrap());
			println!("descendant-ready");
			std::thread::sleep(Duration::from_secs(30));
		}
		_ if std::env::var_os(HOLD).is_some() => {
			std::thread::sleep(Duration::from_secs(30));
		}
		_ => {}
	}
}

fn fixture() -> Command {
	let mut command = Command::new(std::env::current_exe().unwrap());
	command.args(["--exact", "child_fixture", "--nocapture"]);
	command
}

fn raw(handle: &OwnedHandle) -> HANDLE {
	HANDLE(handle.as_raw_handle())
}

fn assert_stopped(handle: &OwnedHandle) {
	// SAFETY: both calls target only the child spawned by this test.
	unsafe {
		let status = WaitForSingleObject(raw(handle), 1_000);
		if status != WAIT_OBJECT_0 {
			let _ = TerminateProcess(raw(handle), 1);
			WaitForSingleObject(raw(handle), 2_000);
		}
		assert_eq!(status, WAIT_OBJECT_0);
	}
}

#[test]
fn std_captures_both_pipe_orders_without_deadlock() {
	for (first, byte, marker) in [
		("stdout", b'x', b"stderr-complete".as_slice()),
		("stderr", b'y', b"stdout-complete".as_slice()),
	] {
		let mut command = fixture();
		command
			.env(FLOOD, first)
			.stdout(Stdio::piped())
			.stderr(Stdio::piped());
		let mut wrap = sync_wrap::CommandWrap::from(command);
		let child = wrap.spawn().unwrap();
		let handle = child
			.process_handle()
			.unwrap()
			.try_clone_to_owned()
			.unwrap();
		let (tx, rx) = mpsc::channel();
		let capture = std::thread::spawn(move || tx.send(child.wait_with_output()).unwrap());
		let result = rx.recv_timeout(Duration::from_secs(5));
		if result.is_err() {
			// SAFETY: this is the owned test child's process handle.
			let _ = unsafe { TerminateProcess(raw(&handle), 1) };
		}
		capture.join().unwrap();
		let output = result
			.expect("both pipes must drain while the child is live")
			.unwrap();
		let (flood, other) = if first == "stdout" {
			(output.stdout, output.stderr)
		} else {
			(output.stderr, output.stdout)
		};
		assert!(output.status.success());
		assert_eq!(
			flood.split(|b| *b != byte).map(<[u8]>::len).max(),
			Some(SIZE)
		);
		assert!(other.windows(marker.len()).any(|window| window == marker));
	}
}

#[tokio::test]
async fn awaits_tokio_child_trait_methods_directly() {
	let mut command = fixture();
	command
		.env(FLOOD, "stderr")
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	let output = async_wrap::CommandWrap::from(tokio::process::Command::from(command))
		.spawn()
		.unwrap()
		.wait_with_output()
		.await
		.unwrap();
	assert!(output.status.success());
	assert_eq!(output.stderr, vec![b'y'; SIZE]);

	let mut command = fixture();
	command
		.env(HOLD, "1")
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	let mut command = tokio::process::Command::from(command);
	command.kill_on_drop(true);
	let mut child = async_wrap::CommandWrap::from(command).spawn().unwrap();
	child.kill().await.unwrap();
	assert!(!child.try_wait().unwrap().unwrap().success());
}

#[derive(Debug)]
struct CheckCommand {
	program: std::ffi::OsString,
	cwd: std::path::PathBuf,
}

impl CheckCommand {
	fn check(&self, command: &Command) {
		assert_eq!(command.get_program(), self.program);
		assert_eq!(command.get_current_dir(), Some(self.cwd.as_path()));
		assert_eq!(command.get_args().next().unwrap(), "--exact");
		assert!(
			command
				.get_envs()
				.any(|(key, value)| key == "TEST_AUDIT" && value.unwrap() == "yes")
		);
	}
}

impl sync_wrap::CommandWrapper for CheckCommand {
	fn pre_spawn(&mut self, command: &mut Command, _: &sync_wrap::CommandWrap) -> io::Result<()> {
		self.check(command);
		Ok(())
	}

	fn post_spawn(
		&mut self,
		command: &mut Command,
		_: &mut Child,
		_: &sync_wrap::CommandWrap,
	) -> io::Result<()> {
		self.check(command);
		Ok(())
	}

	fn wrap_child(
		&mut self,
		child: Box<dyn sync_wrap::ChildWrapper>,
		core: &sync_wrap::CommandWrap,
	) -> io::Result<Box<dyn sync_wrap::ChildWrapper>> {
		self.check(core.command());
		Ok(child)
	}
}

#[test]
fn hook_command_is_real_and_preserved_for_reuse() {
	let mut command = fixture();
	let cwd = std::env::temp_dir();
	command
		.current_dir(&cwd)
		.env("TEST_AUDIT", "yes")
		.stdout(Stdio::null());
	let program = command.get_program().to_owned();
	let mut command = sync_wrap::CommandWrap::from(command);
	command.wrap(CheckCommand { program, cwd });
	for _ in 0..2 {
		assert!(command.spawn().unwrap().wait().unwrap().success());
	}
}

#[derive(Debug)]
struct FailHook {
	post: bool,
	panic: bool,
	handle: Arc<Mutex<Option<OwnedHandle>>>,
}

impl FailHook {
	fn fail<T>(&self) -> io::Result<T> {
		assert!(!self.panic, "intentional hook unwind");
		Err(io::Error::other("intentional hook error"))
	}
}

impl sync_wrap::CommandWrapper for FailHook {
	fn post_spawn(
		&mut self,
		_: &mut Command,
		_: &mut Child,
		_: &sync_wrap::CommandWrap,
	) -> io::Result<()> {
		if self.post { self.fail() } else { Ok(()) }
	}

	fn wrap_child(
		&mut self,
		child: Box<dyn sync_wrap::ChildWrapper>,
		_: &sync_wrap::CommandWrap,
	) -> io::Result<Box<dyn sync_wrap::ChildWrapper>> {
		assert!(self.handle.lock().unwrap().is_some());
		drop(child);
		self.fail()
	}
}

#[test]
fn spawned_process_is_cleaned_after_hook_errors_and_unwinds() {
	for (post, custom) in [(true, false), (false, false), (false, true)] {
		for panic in [false, true] {
			let mut fixture = fixture();
			fixture
				.env(HOLD, "1")
				.stdout(Stdio::null())
				.stderr(Stdio::null());
			let mut command = sync_wrap::CommandWrap::from(fixture);
			let handle = Arc::new(Mutex::new(None));
			command.wrap(FailHook {
				post,
				panic,
				handle: handle.clone(),
			});
			let spawner = |command: &mut Command| {
				let child = command.spawn()?;
				*handle.lock().unwrap() = Some(child.as_handle().try_clone_to_owned()?);
				Ok(child)
			};
			let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
				if custom {
					command.spawn_with_child(|command| Ok(Box::new(spawner(command)?)))
				} else {
					command.spawn_with(spawner)
				}
			}));
			assert_stopped(handle.lock().unwrap().as_ref().unwrap());
			assert_eq!(result.is_err(), panic);
			if let Ok(err) = result {
				assert_eq!(err.unwrap_err().to_string(), "intentional hook error");
			}
			assert_eq!(command.command().get_args().next().unwrap(), "--exact");
		}
	}
}

#[cfg(feature = "job-object")]
#[test]
fn later_hook_failure_stops_the_entire_new_job() {
	use std::{
		io::{BufRead, BufReader},
		time::Instant,
	};
	use windows::Win32::System::JobObjects::{
		JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
		QueryInformationJobObject,
	};

	#[derive(Debug)]
	struct LaterFailure(Arc<Mutex<Option<sync_wrap::JobObjectHandle>>>);

	impl sync_wrap::CommandWrapper for LaterFailure {
		fn wrap_child(
			&mut self,
			mut child: Box<dyn sync_wrap::ChildWrapper>,
			_: &sync_wrap::CommandWrap,
		) -> io::Result<Box<dyn sync_wrap::ChildWrapper>> {
			let job = (child.as_ref() as &dyn std::any::Any)
				.downcast_ref::<sync_wrap::JobObjectChild>()
				.unwrap()
				.job_handle()
				.clone();
			*self.0.lock().unwrap() = Some(job);
			let pipe = BufReader::new(child.stdout().take().unwrap());
			assert!(
				pipe.lines()
					.map(Result::unwrap)
					.any(|line| line.contains("descendant-ready"))
			);
			Err(io::Error::other("failure after job assignment"))
		}
	}

	let mut command = fixture();
	command
		.env(DESCENDANT, "1")
		.stdout(Stdio::piped())
		.stderr(Stdio::null());
	let job = Arc::new(Mutex::new(None));
	let mut command = sync_wrap::CommandWrap::from(command);
	command
		.wrap(sync_wrap::JobObject)
		.wrap(LaterFailure(job.clone()));
	assert_eq!(
		command.spawn().unwrap_err().to_string(),
		"failure after job assignment"
	);

	let job = job.lock().unwrap().take().unwrap();
	let deadline = Instant::now() + Duration::from_secs(5);
	loop {
		let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
		// SAFETY: the test retains the job and supplies a correctly sized writable structure.
		unsafe {
			QueryInformationJobObject(
				Some(HANDLE(job.as_handle().as_raw_handle())),
				JobObjectBasicAccountingInformation,
				(&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
				size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
				None,
			)
			.unwrap();
		}
		assert_eq!(info.TotalProcesses, 2);
		if info.ActiveProcesses == 0 {
			break;
		}
		if Instant::now() >= deadline {
			job.terminate(1).unwrap();
			panic!("a descendant survived a later spawn-hook failure");
		}
		std::thread::sleep(Duration::from_millis(10));
	}
}

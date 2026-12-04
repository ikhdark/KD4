//! Composable wrappers over process::Command.
//!
//! # Quick start
//!
//! ```toml
//! [dependencies]
//! process-wrap = { version = "11.0.0", features = ["std"] }
//! ```
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust,no_run")]
//! use process_wrap::std::*;
//!
//! let mut command = CommandWrap::with_new("watch", |command| { command.arg("ls"); });
//! #[cfg(unix)] { command.wrap(ProcessGroup::leader()); }
//! #[cfg(windows)] { command.wrap(JobObject); }
//! let mut child = command.spawn()?;
//! let status = child.wait()?;
//! dbg!(status);
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! ## Migrating from command-group
//!
//! The above example is equivalent to the `command-group` 5.x usage. To migrate from versions 4.x
//! and below, replace `ProcessGroup::leader()` with `ProcessSession`.
//!
//! # Overview
//!
//! This crate provides a composable set of wrappers over `process::Command` (either from std or
//! from Tokio). It is a more flexible and composable successor to the `command-group` crate, and is
//! meant to be adaptable to additional use cases: for example spawning processes in PTYs currently
//! requires a different crate (such as `pty-process`) which won't function with `command-group`.
//! Implementing a PTY wrapper for `process-wrap` would instead keep the same API and be composable
//! with the existing process group/session implementations.
//!
//! # Usage
//!
//! The core API is [`CommandWrap`][std-CommandWrap] and [`CommandWrap`][tokio-CommandWrap],
//! which can be constructed either directly from an existing `process::Command`:
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! use process_wrap::std::*;
//! use std::process::Command;
//! let mut command = Command::new("ls");
//! command.arg("-l");
//! let mut command = CommandWrap::from(command);
//! #[cfg(unix)] { command.wrap(ProcessGroup::leader()); }
//! #[cfg(windows)] { command.wrap(JobObject); }
//! ```
//!
//! ...or with a somewhat more ergonomic closure pattern:
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! use process_wrap::std::*;
//! let mut command = CommandWrap::with_new("ls", |command| { command.arg("-l"); });
//! #[cfg(unix)] { command.wrap(ProcessGroup::leader()); }
//! #[cfg(windows)] { command.wrap(JobObject); }
//! ```
//!
//! When targeting a single platform, a fluent style is possible. For example, on Unix:
//!
#![cfg_attr(
	not(all(unix, feature = "std", feature = "process-group")),
	doc = "```ignore"
)]
#![cfg_attr(
	all(unix, feature = "std", feature = "process-group"),
	doc = "```rust"
)]
//! use process_wrap::std::*;
//! CommandWrap::with_new("ls", |command| { command.arg("-l"); })
//!    .wrap(ProcessGroup::leader());
//! ```
//!
//! The `wrap` method can be called multiple times to add multiple wrappers. The order of the
//! wrappers can be important, as they are applied in the order they are added. The documentation
//! for each wrapper will specify ordering concerns.
//!
//! The `spawn` method is used to spawn the process, after which the `Child` can be interacted with.
//! Methods on `Child` mimic those on `process::Child`, but may be customised by the wrappers. For
//! example, `kill` will send a signal to the process group if the `ProcessGroup` wrapper is used.
//!
//! # KillOnDrop and CreationFlags
//!
//! The options set on an underlying `Command` are not queryable from library or user code. In most
//! cases this is not an issue; however on Windows, the `JobObject` wrapper needs to know the value
//! of `.kill_on_drop()` and any `.creation_flags()` set. The `KillOnDrop` and `CreationFlags` are
//! "shims" that _should_ be used instead of the aforementioned methods on `Command`. They will
//! internally set the values on the `Command` and also store them in the wrapper, so that wrappers
//! are able to access them.
//!
//! In practice:
//!
//! ## Instead of the tokio-only `.kill_on_drop(true)`:
//!
#![cfg_attr(
	not(all(feature = "tokio1", feature = "kill-on-drop")),
	doc = "```ignore"
)]
#![cfg_attr(all(feature = "tokio1", feature = "kill-on-drop"), doc = "```rust")]
//! use process_wrap::tokio::*;
//! let mut command = CommandWrap::with_new("ls", |command| { command.arg("-l"); });
//! command.wrap(KillOnDrop);
//! ```
//!
//! ## Instead of `.creation_flags(CREATE_NO_WINDOW)` (Windows-only):
//!
#![cfg_attr(
	not(all(target_os = "windows", feature = "creation-flags", feature = "std")),
	doc = "```ignore"
)]
#![cfg_attr(
	all(target_os = "windows", feature = "creation-flags", feature = "std"),
	doc = "```rust,no_run"
)]
//! use process_wrap::std::*;
//! use windows::Win32::System::Threading::*;
//! let mut command = CommandWrap::with_new("ls", |command| { command.arg("-l"); });
//! command.wrap(CreationFlags(CREATE_NO_WINDOW.0));
//! ```
//!
//! Internally the `JobObject` wrapper always sets the `CREATE_SUSPENDED` flag, but as it is able to
//! access the `CreationFlags` value it will either resume the process after setting up, or leave it
//! suspended if `CREATE_SUSPENDED` was explicitly set. `CreationFlags` and `JobObject` may be
//! registered in either order.
//!
//! # Extension
//!
//! The crate is designed to be extensible, and new wrappers can be added by implementing the
//! required traits. The std and Tokio sides are completely separate, due to the different
//! underlying APIs. Of course you can (and should) re-use/share code wherever possible if
//! implementing both.
//!
//! At minimum, you must implement [`CommandWrapper`][std-CommandWrapper] and/or
//! [`CommandWrapper`][tokio-CommandWrapper]. These provide the same functionality
//! (and indeed internally are generated using a common macro), but differ in the exact types used.
//! Here's the most basic impl (shown for Tokio):
//!
#![cfg_attr(not(feature = "tokio1"), doc = "```ignore")]
#![cfg_attr(feature = "tokio1", doc = "```rust")]
//! use process_wrap::tokio::*;
//! #[derive(Debug)]
//! pub struct YourWrapper;
//! impl CommandWrapper for YourWrapper {}
//! ```
//!
//! The trait provides extension or hook points into the lifecycle of a `Command`:
//!
//! - **`fn extend(&mut self, other: Self)`** is called if `.wrap(YourWrapper)` is done twice.
//!   Only one wrapper of a given type can exist, so this gives the stored instance an opportunity to
//!   incorporate all or part of the second, concretely typed wrapper. By default, this does nothing
//!   (that is, only the first registered wrapper instance of a type applies).
//!
//! - **`fn pre_spawn(&mut self, command: &mut Command, core: &CommandWrap) -> io::Result<()>`**
//!   is called before spawning and gives mutable access to the command. It also gives mutable
//!   access to the wrapper instance, so state can be stored if needed. The `core` reference gives
//!   access to data from other wrappers; for example, that's how `CreationFlags` on Windows works
//!   along with `JobObject`. By default it succeeds without doing anything.
//!
//! - **`fn post_spawn(&mut self, command: &mut Command, child: &mut Child, core: &CommandWrap) -> io::Result<()>`**
//!   is called after spawning and can update the command or child. By default it succeeds without
//!   doing anything. `Command` and `Child` come from the chosen frontend (`std::process` or
//!   `tokio::process`).
//!
//! - **`fn wrap_child(&mut self, child: Box<dyn ChildWrapper>, core: &CommandWrap) -> io::Result<Box<dyn ChildWrapper>>`**
//!   is called after all `post_spawn()`s have run. If your wrapper needs to override methods on
//!   the child, return an instance of your own type implementing that frontend's `ChildWrapper`.
//!   Child wraps are applied in registration order, so the last wrapper is outermost. If your
//!   functionality is order-dependent, document the required order. By default the input `child`
//!   is returned as-is.
//!
//! ## An Example Logging Wrapper
//!
//! Let's implement a logging wrapper that redirects a `Command`'s `stdout` and `stderr` into a
//! text file. We can use `std::io::pipe` to merge `stdout` and `stderr` into one channel, then
//! `std::io::copy` in a background thread to non-blockingly stream that data to disk as it comes
//! in.
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! # use process_wrap::std::{CommandWrap, CommandWrapper};
//! # use std::{fs::File, io, path::PathBuf, process::Command, thread};
//! #[derive(Debug)]
//! struct LogFile {
//!     path: PathBuf,
//! }
//!
//! impl LogFile {
//!     fn new(path: impl Into<PathBuf>) -> Self {
//!         Self { path: path.into() }
//!     }
//! }
//!
//! impl CommandWrapper for LogFile {
//!     fn pre_spawn(&mut self, command: &mut Command, _core: &CommandWrap) -> io::Result<()> {
//!         let mut logfile = File::create(&self.path)?;
//!         let (mut rx, tx) = io::pipe()?;
//!         let stdout = tx.try_clone()?;
//!
//!         thread::Builder::new().spawn(move || io::copy(&mut rx, &mut logfile).map(|_| ()))?;
//!
//!         command.stdout(stdout).stderr(tx);
//!         Ok(())
//!     }
//! }
//! ```
//!
//! This detaches the logging thread: the caller cannot observe copy errors or know when copying
//! is complete. If the process exits first, the OS closes its handles, but output that has not yet
//! been copied can be lost. Store the thread's `JoinHandle` and join it from `ChildWrapper::wait`.
//! Wait for the child first. If that fails, return the wait error without joining: a running child
//! may still hold the pipe open. The caller can retry, or terminate the child and then wait again.
//! After a successful child wait, report any logging I/O error and convert a logger panic to an
//! I/O error. Dropping the child wrapper without waiting does not guarantee logging has completed.
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! # use process_wrap::std::{ChildWrapper, CommandWrap, CommandWrapper};
//! # use std::{
//! #     fs::File,
//! #     io, mem,
//! #     path::PathBuf,
//! #     process::{Command, ExitStatus},
//! #     thread::{self, JoinHandle},
//! # };
//! #[derive(Debug)]
//! struct LogFile {
//!     path: PathBuf,
//!     thread: Option<JoinHandle<io::Result<()>>>,
//! }
//!
//! impl LogFile {
//!     fn new(path: impl Into<PathBuf>) -> Self {
//!         Self {
//!          path: path.into(),
//!          thread: None,
//!         }
//!     }
//! }
//!
//! impl CommandWrapper for LogFile {
//!     fn pre_spawn(&mut self, command: &mut Command, _core: &CommandWrap) -> io::Result<()> {
//!         let mut logfile = File::create(&self.path)?;
//!         let (mut rx, tx) = io::pipe()?;
//!         let stdout = tx.try_clone()?;
//!
//!         self.thread = Some(
//!             thread::Builder::new().spawn(move || io::copy(&mut rx, &mut logfile).map(|_| ()))?,
//!         );
//!
//!         command.stdout(stdout).stderr(tx);
//!         Ok(())
//!     }
//!
//!     fn wrap_child(
//!         &mut self,
//!         child: Box<dyn ChildWrapper>,
//!         _core: &CommandWrap,
//!     ) -> io::Result<Box<dyn ChildWrapper>> {
//!         let wrapped_child = LogFileChild {
//!          inner: child,
//!          thread: mem::take(&mut self.thread),
//!         };
//!         Ok(Box::new(wrapped_child))
//!     }
//! }
//!
//! #[derive(Debug)]
//! struct LogFileChild {
//!     inner: Box<dyn ChildWrapper>,
//!     thread: Option<JoinHandle<io::Result<()>>>,
//! }
//!
//! impl ChildWrapper for LogFileChild {
//!     fn inner(&self) -> &dyn ChildWrapper {
//!         &*self.inner
//!     }
//!
//!     fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
//!         &mut *self.inner
//!     }
//!
//!     fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
//!         self.inner
//!     }
//!
//!     #[cfg(windows)]
//!     fn process_handle(
//!         &self,
//!     ) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
//!         self.inner.process_handle()
//!     }
//!
//!     fn wait(&mut self) -> io::Result<ExitStatus> {
//!         let exit_status = self.inner.wait()?;
//!
//!         if let Some(thread) = self.thread.take() {
//!             thread.join().map_err(|_| io::Error::other("logging thread panicked"))??;
//!         }
//!
//!         Ok(exit_status)
//!     }
//! }
//! ```
//!
//! There is one last issue: after the child exits, joining the logging thread can still block.
//! The copy reads until EOF, which only happens after *all* copies of `tx` are dropped. `Command`
//! retains its copies even after `.spawn()`. In `CommandWrapper::post_spawn()`, replace its
//! `stdout` and `stderr` with `Stdio::null()` to close those copies without changing the
//! already-spawned child's streams. The logging thread will reach EOF once the child and any
//! descendants that inherited its writers also close them.
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! # use process_wrap::std::{CommandWrap, CommandWrapper};
//! # use std::{
//! #     io,
//! #     path::PathBuf,
//! #     process::{Child, Command, Stdio},
//! #     thread::JoinHandle,
//! # };
//! # #[derive(Debug)]
//! # struct LogFile {
//! #     path: PathBuf,
//! #     thread: Option<JoinHandle<io::Result<()>>>,
//! # }
//! #
//! impl CommandWrapper for LogFile {
//!     // ... snip ...
//!     fn post_spawn(
//!         &mut self,
//!         command: &mut Command,
//!         _child: &mut Child,
//!         _core: &CommandWrap,
//!     ) -> io::Result<()> {
//!         command.stdout(Stdio::null()).stderr(Stdio::null());
//!
//!         Ok(())
//!     }
//!     // ... snip ...
//! }
//! ```
//!
//! Finally, we can test that our new command-wrapper works:
//!
#![cfg_attr(not(feature = "std"), doc = "```ignore")]
#![cfg_attr(feature = "std", doc = "```rust")]
//! # use process_wrap::std::{ChildWrapper, CommandWrap, CommandWrapper};
//! # use std::{
//! #     error::Error,
//! #     fs::{self, File},
//! #     io, mem,
//! #     path::PathBuf,
//! #     process::{Child, Command, ExitStatus, Stdio},
//! #     thread::{self, JoinHandle},
//! # };
//! # use tempfile::NamedTempFile;
//! # #[derive(Debug)]
//! # struct LogFile {
//! #     path: PathBuf,
//! #     thread: Option<JoinHandle<io::Result<()>>>,
//! # }
//! #
//! # impl LogFile {
//! #     fn new(path: impl Into<PathBuf>) -> Self {
//! #         Self {
//! #          path: path.into(),
//! #          thread: None,
//! #         }
//! #     }
//! # }
//! #
//! # impl CommandWrapper for LogFile {
//! #     fn pre_spawn(&mut self, command: &mut Command, _core: &CommandWrap) -> io::Result<()> {
//! #         let mut logfile = File::create(&self.path)?;
//! #         let (mut rx, tx) = io::pipe()?;
//! #         let stdout = tx.try_clone()?;
//! #
//! #         self.thread = Some(
//! #             thread::Builder::new().spawn(move || io::copy(&mut rx, &mut logfile).map(|_| ()))?,
//! #         );
//! #
//! #         command.stdout(stdout).stderr(tx);
//! #         Ok(())
//! #     }
//! #
//! #     fn post_spawn(
//! #         &mut self,
//! #         command: &mut Command,
//! #         _child: &mut Child,
//! #         _core: &CommandWrap,
//! #     ) -> io::Result<()> {
//! #         command.stdout(Stdio::null()).stderr(Stdio::null());
//! #
//! #         Ok(())
//! #     }
//! #
//! #     fn wrap_child(
//! #         &mut self,
//! #         child: Box<dyn ChildWrapper>,
//! #         _core: &CommandWrap,
//! #     ) -> io::Result<Box<dyn ChildWrapper>> {
//! #         let wrapped_child = LogFileChild {
//! #          inner: child,
//! #          thread: mem::take(&mut self.thread),
//! #         };
//! #         Ok(Box::new(wrapped_child))
//! #     }
//! # }
//! #
//! # #[derive(Debug)]
//! # struct LogFileChild {
//! #     inner: Box<dyn ChildWrapper>,
//! #     thread: Option<JoinHandle<io::Result<()>>>,
//! # }
//! #
//! # impl ChildWrapper for LogFileChild {
//! #     fn inner(&self) -> &dyn ChildWrapper {
//! #         &*self.inner
//! #     }
//! #
//! #     fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
//! #         &mut *self.inner
//! #     }
//! #
//! #     fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
//! #         self.inner
//! #     }
//! #
//! #     #[cfg(windows)]
//! #     fn process_handle(
//! #         &self,
//! #     ) -> Option<std::os::windows::io::BorrowedHandle<'_>> {
//! #         self.inner.process_handle()
//! #     }
//! #
//! #     fn wait(&mut self) -> io::Result<ExitStatus> {
//! #         let exit_status = self.inner.wait()?;
//! #
//! #         if let Some(thread) = self.thread.take() {
//! #             thread.join().map_err(|_| io::Error::other("logging thread panicked"))??;
//! #         }
//! #
//! #         Ok(exit_status)
//! #     }
//! # }
//! #
//! fn main() -> Result<(), Box<dyn Error>> {
//!     #[cfg(windows)]
//!     let mut command = CommandWrap::with_new("cmd", |command| {
//!         command.args(["/c", "echo Hello && echo World 1>&2"]);
//!     });
//!     #[cfg(unix)]
//!     let mut command = CommandWrap::with_new("sh", |command| {
//!         command.args(["-c", "echo Hello && echo World 1>&2"]);
//!     });
//!
//!     let logfile = NamedTempFile::new()?;
//!     let logfile_path = logfile.path();
//!
//!     command.wrap(LogFile::new(logfile_path)).spawn()?.wait()?;
//!
//!     let logfile_lines: Vec<String> = fs::read_to_string(logfile_path)?
//!         .lines()
//!         .map(|l| l.trim().into())
//!         .collect();
//!     assert_eq!(logfile_lines, vec!["Hello", "World"]);
//!
//!     Ok(())
//! }
//! ```
//!
//! # Features
//!
//! ## Frontends
//!
//! The default features do not enable a frontend, so you must choose one of the following:
//!
//! - `std`: enables the std-based API.
//! - `tokio1`: enables the Tokio-based API.
//!
//! Both can exist at the same time, but generally you'll want to use one or the other.
//!
//! ## Wrappers
//!
//! - `creation-flags`: **default**, enables the creation flags wrapper (Windows-only).
//! - `job-object`: **default**, enables the job object wrapper (Windows-only).
//! - `kill-on-drop`: **default**, enables the kill on drop wrapper.
//! - `process-group`: **default**, enables the process group wrapper (Unix-only).
//! - `process-session`: **default**, enables the process session wrapper (Unix-only).
//! - `reset-sigmask`: enables the sigmask reset wrapper (Unix-only).
//! - `propagate-thread-death`: enables the propagate thread death wrapper (Linux-only).
//!
//!
// Links to items of a frontend which may not be enabled: to docs.rs when it isn't.
#![cfg_attr(feature = "std", doc = "[std-CommandWrap]: crate::std::CommandWrap")]
#![cfg_attr(
	not(feature = "std"),
	doc = concat!(
		"[std-CommandWrap]: https://docs.rs/process-wrap/",
		env!("CARGO_PKG_VERSION"),
		"/process_wrap/std/struct.CommandWrap.html"
	)
)]
#![cfg_attr(
	feature = "std",
	doc = "[std-CommandWrapper]: crate::std::CommandWrapper"
)]
#![cfg_attr(
	not(feature = "std"),
	doc = concat!(
		"[std-CommandWrapper]: https://docs.rs/process-wrap/",
		env!("CARGO_PKG_VERSION"),
		"/process_wrap/std/trait.CommandWrapper.html"
	)
)]
#![cfg_attr(
	feature = "tokio1",
	doc = "[tokio-CommandWrap]: crate::tokio::CommandWrap"
)]
#![cfg_attr(
	not(feature = "tokio1"),
	doc = concat!(
		"[tokio-CommandWrap]: https://docs.rs/process-wrap/",
		env!("CARGO_PKG_VERSION"),
		"/process_wrap/tokio/struct.CommandWrap.html"
	)
)]
#![cfg_attr(
	feature = "tokio1",
	doc = "[tokio-CommandWrapper]: crate::tokio::CommandWrapper"
)]
#![cfg_attr(
	not(feature = "tokio1"),
	doc = concat!(
		"[tokio-CommandWrapper]: https://docs.rs/process-wrap/",
		env!("CARGO_PKG_VERSION"),
		"/process_wrap/tokio/trait.CommandWrapper.html"
	)
)]
#![doc(html_favicon_url = "https://watchexec.github.io/logo:command-group.svg")]
#![doc(html_logo_url = "https://watchexec.github.io/logo:command-group.svg")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs)]

pub(crate) mod generic_wrap;

#[cfg(feature = "std")]
pub mod std;

#[cfg(feature = "tokio1")]
pub mod tokio;

#[cfg(all(
	target_os = "linux",
	feature = "propagate-thread-death",
	any(feature = "std", feature = "tokio1")
))]
mod linux;

#[cfg(all(
	windows,
	feature = "job-object",
	any(feature = "std", feature = "tokio1")
))]
mod windows;

/// Internal memoization of the exit status of a child process.
#[allow(dead_code)] // easier than listing exactly which featuresets use it
#[derive(Debug)]
pub(crate) enum ChildExitStatus {
	Running,
	Exited(::std::process::ExitStatus),
}

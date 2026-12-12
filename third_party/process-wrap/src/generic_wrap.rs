#![cfg_attr(
	not(any(feature = "std", feature = "tokio1")),
	allow(unused_macros, unused_imports)
)]

#[cfg(all(windows, any(feature = "std", feature = "tokio1")))]
pub(crate) struct SpawnRollback(Option<::std::os::windows::io::OwnedHandle>);

#[cfg(all(windows, any(feature = "std", feature = "tokio1")))]
impl SpawnRollback {
	pub(crate) fn new(
		handle: ::std::os::windows::io::BorrowedHandle<'_>,
	) -> ::std::io::Result<Self> {
		match handle.try_clone_to_owned() {
			Ok(owned) => Ok(Self(Some(owned))),
			Err(error) => {
				Self::stop(handle);
				Err(error)
			}
		}
	}

	pub(crate) fn disarm(&mut self) {
		self.0 = None;
	}

	fn stop(handle: ::std::os::windows::io::BorrowedHandle<'_>) {
		use ::std::os::windows::io::AsRawHandle;
		use ::windows::Win32::{
			Foundation::HANDLE,
			System::Threading::{TerminateProcess, WaitForSingleObject},
		};
		let handle = HANDLE(handle.as_raw_handle());
		// SAFETY: the borrowed handle remains live and represents the spawned process.
		unsafe {
			if TerminateProcess(handle, 1).is_ok() {
				WaitForSingleObject(handle, u32::MAX);
			}
		}
	}
}

#[cfg(all(windows, any(feature = "std", feature = "tokio1")))]
impl Drop for SpawnRollback {
	fn drop(&mut self) {
		use ::std::os::windows::io::AsHandle;
		if let Some(handle) = &self.0 {
			Self::stop(handle.as_handle());
		}
	}
}

#[cfg(all(
	windows,
	feature = "job-object",
	any(feature = "std", feature = "tokio1")
))]
#[derive(Default)]
pub(crate) struct JobRollback(Vec<crate::windows::JobObjectHandle>);

#[cfg(all(
	windows,
	feature = "job-object",
	any(feature = "std", feature = "tokio1")
))]
impl JobRollback {
	pub(crate) fn track(&mut self, job: &crate::windows::JobObjectHandle) {
		use ::std::os::windows::io::{AsHandle, AsRawHandle};

		// Clones of a JobObjectHandle share the same owned Windows handle.
		let handle = job.as_handle().as_raw_handle();
		if !self.0.iter().any(|job| job.as_handle().as_raw_handle() == handle) {
			self.0.push(job.clone());
		}
	}

	pub(crate) fn disarm(&mut self) {
		self.0.clear();
	}
}

#[cfg(all(
	windows,
	feature = "job-object",
	any(feature = "std", feature = "tokio1")
))]
impl Drop for JobRollback {
	fn drop(&mut self) {
		for job in &self.0 {
			let _ = job.terminate(1);
		}
	}
}

macro_rules! Wrap {
	($command:ty, $child:ty, $childer:ident, $first_child_wrapper:expr) => {
		trait ErasedCommandWrapper: ::std::fmt::Debug + Send + Sync {
			fn as_command_wrapper_mut(&mut self) -> &mut dyn CommandWrapper;
			fn as_any(&self) -> &dyn ::std::any::Any;
			fn as_any_mut(&mut self) -> &mut dyn ::std::any::Any;
		}

		impl<W: CommandWrapper + 'static> ErasedCommandWrapper for W {
			fn as_command_wrapper_mut(&mut self) -> &mut dyn CommandWrapper {
				self
			}

			fn as_any(&self) -> &dyn ::std::any::Any {
				self
			}

			fn as_any_mut(&mut self) -> &mut dyn ::std::any::Any {
				self
			}
		}

		/// A wrapper around a `Command` that allows for additional functionality to be added.
		///
		/// This is the core type of the `process-wrap` crate. It is a wrapper around a
		#[doc = concat!("[`", stringify!($command), "`].")]
		#[derive(Debug)]
		pub struct CommandWrap {
			command: Option<$command>,
			wrappers: ::indexmap::IndexMap<
				::std::any::TypeId,
				Option<Box<dyn ErasedCommandWrapper>>,
			>,
		}

		impl CommandWrap {
			/// Create from a program name and a closure to configure the command.
			///
			/// This is a convenience method that creates a new `Command` and then calls the closure
			/// to configure it. The `Command` is then wrapped and returned.
			///
			#[doc = concat!("Alternatively, use `From`/`Into` to convert a [`", stringify!($command),"`] to a [`", stringify!(CommandWrap), "`].")]
			pub fn with_new(
				program: impl AsRef<::std::ffi::OsStr>,
				init: impl FnOnce(&mut $command),
			) -> Self {
				let mut command = <$command>::new(program);
				init(&mut command);
				Self {
					command: Some(command),
					wrappers: ::indexmap::IndexMap::new(),
				}
			}

			/// Get a reference to the wrapped command.
			///
			/// # Panics
			/// Panics from `pre_spawn` or `post_spawn`, which receive the command as a
			/// separate mutable reference. The command is available again in `wrap_child`.
			pub fn command(&self) -> &$command {
				self.command.as_ref().expect("use the command argument in pre_spawn or post_spawn")
			}

			/// Get a mutable reference to the wrapped command.
			pub fn command_mut(&mut self) -> &mut $command {
				self.command.as_mut().expect("command is not borrowed by a hook")
			}

			/// Get the wrapped command.
			pub fn into_command(self) -> $command {
				self.command.expect("command is not borrowed by a hook")
			}

			/// Add a wrapper to the command.
			///
			/// This is a lazy method, and the wrapper is not actually applied until `spawn` is
			/// called.
			///
			/// Only one wrapper of a given type can be applied to a command. If `wrap` is called
			/// twice with the same type, the existing wrapper receives the newly registered wrapper
			/// through its typed `extend` hook and can merge its configuration. If the hook does
			/// nothing, the _new_ wrapper is silently discarded.
			///
			/// Returns `&mut self` for chaining.
			pub fn wrap<W: CommandWrapper + 'static>(&mut self, wrapper: W) -> &mut Self {
				let typeid = ::std::any::TypeId::of::<W>();
				let mut wrapper = Some(wrapper);
				let extant = self.wrappers.entry(typeid).or_insert_with(|| {
					Some(Box::new(wrapper.take().unwrap()) as Box<dyn ErasedCommandWrapper>)
				});
				if let Some(wrapper) = wrapper {
					extant
						.as_mut()
						.expect("wrap() cannot run while the matching wrapper's hook is active")
						.as_any_mut()
						.downcast_mut::<W>()
						.expect("downcasting is guaranteed to succeed due to wrap()'s internals")
						.extend(wrapper);
				}

				self
			}

			#[inline]
			fn with_wrapper_at<T>(
				&mut self,
				index: usize,
				invoke: impl FnOnce(
					&mut dyn CommandWrapper,
					&CommandWrap,
				) -> ::std::io::Result<T>,
			) -> ::std::io::Result<T> {
				let mut wrapper = self
					.wrappers
					.get_index_mut(index)
					.expect("wrapper indices cannot disappear during ordered hook traversal")
					.1
					.take()
					.expect("each wrapper is present when its lifecycle hook begins");

				let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
					invoke(wrapper.as_command_wrapper_mut(), self)
				}));

				let slot = self
					.wrappers
					.get_index_mut(index)
					.expect("wrapper registrations cannot disappear while their hooks run")
					.1;
				debug_assert!(slot.is_none());
				*slot = Some(wrapper);

				match result {
					Ok(result) => result,
					Err(payload) => ::std::panic::resume_unwind(payload),
				}
			}

			#[inline]
			fn run_pre_spawn(&mut self, command: &mut $command) -> ::std::io::Result<()> {
				for index in 0..self.wrappers.len() {
					#[cfg(feature = "tracing")]
					{
						let id = self
								.wrappers
								.get_index(index)
								.expect("wrapper indices cannot disappear during ordered hook traversal").0;
						::tracing::debug!(?id, "pre_spawn");
					}
					self.with_wrapper_at(index, |wrapper, core| {
						wrapper.pre_spawn(command, core)
					})?;
				}

				Ok(())
			}

			#[cfg(all(windows, feature = "job-object"))]
			fn track_child_jobs(
				mut child: &dyn $childer,
				rollback: &mut $crate::generic_wrap::JobRollback,
			) {
				loop {
					if let Some(job_child) =
						(child as &dyn ::std::any::Any).downcast_ref::<super::JobObjectChild>()
					{
						rollback.track(job_child.job_handle());
					}

					let next = child.inner();
					if same_child(child, next) {
						break;
					}
					child = next;
				}
			}

			#[inline]
			fn run_wrap_child(
				&mut self,
				mut child: Box<dyn $childer>,
				#[cfg(all(windows, feature = "job-object"))]
				mut job_rollback: $crate::generic_wrap::JobRollback,
			) -> ::std::io::Result<Box<dyn $childer>> {
				for index in 0..self.wrappers.len() {
					#[cfg(all(windows, feature = "job-object"))]
					if index != 0 {
						// Retain jobs introduced by earlier hooks before this hook consumes the child.
						Self::track_child_jobs(child.as_ref(), &mut job_rollback);
					}
					#[cfg(feature = "tracing")]
					{
						let id = self
								.wrappers
								.get_index(index)
								.expect("wrapper indices cannot disappear during ordered hook traversal").0;
						::tracing::debug!(?id, "wrap_child");
					}
					child = self.with_wrapper_at(index, |wrapper, core| {
						wrapper.wrap_child(child, core)
					})?;
				}

				#[cfg(all(windows, feature = "job-object"))]
				job_rollback.disarm();
				Ok(child)
			}

			#[inline]
			fn with_command<T>(
				&mut self,
				invoke: impl FnOnce(
					&mut CommandWrap,
					&mut $command,
				) -> ::std::io::Result<T>,
			) -> ::std::io::Result<T> {
				let mut command = self.command.take().expect("command is not borrowed by a hook");
				let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
					invoke(self, &mut command)
				}));

				self.command = Some(command);

				match result {
					Ok(result) => result,
					Err(payload) => ::std::panic::resume_unwind(payload),
				}
			}

			#[inline]
			fn spawn_inner(
				&mut self,
				command: &mut $command,
				spawner: impl FnOnce(&mut $command) -> ::std::io::Result<$child>,
			) -> ::std::io::Result<$child> {
				self.run_pre_spawn(command)?;

				let mut child = spawner(command)?;
				for index in 0..self.wrappers.len() {
					#[cfg(feature = "tracing")]
					{
						let id = self
								.wrappers
								.get_index(index)
								.expect("wrapper indices cannot disappear during ordered hook traversal").0;
						::tracing::debug!(?id, "post_spawn");
					}
					self.with_wrapper_at(index, |wrapper, core| {
						wrapper.post_spawn(command, &mut child, core)
					})?;
				}

				Ok(child)
			}

			/// Spawn the command, returning a `Child` that can be interacted with.
			///
			/// In order, this runs all the `pre_spawn` hooks, then spawns the command, then runs
			/// all the `post_spawn` hooks, then stacks all the `wrap_child`s. As it returns a boxed
			/// trait object, only the methods from the trait are available directly; however you
			/// may downcast to the concrete type of the last applied wrapper if you need to.
			pub fn spawn(&mut self) -> ::std::io::Result<Box<dyn $childer>> {
				self.spawn_with(|command| command.spawn())
			}

			/// Spawn the command using a custom native-child spawner function.
			///
			/// This is like [`spawn`](Self::spawn), but instead of calling `command.spawn()`
			/// directly, it calls the provided closure to create the native child process. This is
			/// useful when you need to use a platform-specific spawning mechanism that still returns
			#[doc = concat!("a [`", stringify!($child), "`].")]
			///
			/// The lifecycle is the same as `spawn`: all `pre_spawn` hooks run first, then
			/// the provided closure is called, then `post_spawn` hooks, then `wrap_child`.
			pub fn spawn_with(
				&mut self,
				spawner: impl FnOnce(&mut $command) -> ::std::io::Result<$child>,
			) -> ::std::io::Result<Box<dyn $childer>> {
				#[cfg(windows)]
				let mut rollback = None;
				#[cfg(windows)]
				let has_hooks = !self.wrappers.is_empty();
				let child = self.with_command(|core, command| {
					core.spawn_inner(command, |command| {
						let child = spawner(command)?;
						#[cfg(windows)]
						if has_hooks {
							rollback = $childer::process_handle(&child)
								.map($crate::generic_wrap::SpawnRollback::new)
								.transpose()?;
						}
						Ok(child)
					})
				})?;
				let child = Box::new(
					#[allow(clippy::redundant_closure_call)]
					$first_child_wrapper(child),
				) as Box<dyn $childer>;
				let child = self.run_wrap_child(
					child,
					#[cfg(all(windows, feature = "job-object"))]
					$crate::generic_wrap::JobRollback::default(),
				)?;
				#[cfg(windows)]
				if let Some(rollback) = &mut rollback {
					rollback.disarm();
				}
				Ok(child)
			}

			/// Spawn the command using a custom boxed-child spawner function.
			///
			/// This is the spawning path for custom child implementations which do not return the
			#[doc = concat!("native [`", stringify!($child), "`] type. The closure must return a boxed [`", stringify!($childer), "`] trait object.")]
			///
			/// All `pre_spawn` hooks run first, then the provided closure is called, then
			/// `wrap_child` hooks are applied. `post_spawn` is intentionally skipped because that
			#[doc = concat!("hook requires a native [`", stringify!($child), "`]. Use [`spawn_with`](Self::spawn_with) when the spawner returns one.")]
			/// The spawner must arrange any cleanup that would otherwise happen in `post_spawn`,
			/// such as closing pipe writers retained by the command.
			pub fn spawn_with_child(
				&mut self,
				spawner: impl FnOnce(
					&mut $command,
				) -> ::std::io::Result<Box<dyn $childer>>,
			) -> ::std::io::Result<Box<dyn $childer>> {
				let child = self.with_command(|core, command| {
					core.run_pre_spawn(command)?;
					spawner(command)
				})?;
				#[cfg(all(windows, feature = "job-object"))]
				let job_rollback = {
					let mut rollback = $crate::generic_wrap::JobRollback::default();
					if !self.wrappers.is_empty() {
						// A boxed spawner can supply a job before any wrapping hook runs.
						Self::track_child_jobs(child.as_ref(), &mut rollback);
					}
					rollback
				};
				#[cfg(windows)]
				let mut rollback = if self.wrappers.is_empty() {
					None
				} else {
					child.process_handle()
						.or_else(|| child.try_inner_child().and_then($childer::process_handle))
						.map($crate::generic_wrap::SpawnRollback::new)
						.transpose()?
				};
				let child = self.run_wrap_child(
					child,
					#[cfg(all(windows, feature = "job-object"))]
					job_rollback,
				)?;
				#[cfg(windows)]
				if let Some(rollback) = &mut rollback {
					rollback.disarm();
				}
				Ok(child)
			}

			/// Check if a wrapper of a given type is present.
			pub fn has_wrap<W: CommandWrapper + 'static>(&self) -> bool {
				let typeid = ::std::any::TypeId::of::<W>();
				self.wrappers.contains_key(&typeid)
			}

			/// Get a reference to a wrapper of a given type.
			///
			/// This is useful for getting access to the state of a wrapper, generally from within
			/// another wrapper.
			///
			/// Returns `None` if the wrapper is not present. While a wrapper's lifecycle hook is
			/// running, that active wrapper remains registered but is temporarily unavailable through
			/// this method; peer wrappers remain available. To merely check registration, use
			/// `has_wrap` instead.
			pub fn get_wrap<W: CommandWrapper + 'static>(&self) -> Option<&W> {
				let typeid = ::std::any::TypeId::of::<W>();
				self.wrappers
					.get(&typeid)
					.and_then(Option::as_deref)
					.map(|wrapper| {
						wrapper
							.as_any()
							.downcast_ref()
							.expect("downcasting is guaranteed to succeed due to wrap()'s internals")
					})
			}
		}

		impl From<Command> for CommandWrap {
			fn from(command: $command) -> Self {
				Self {
					command: Some(command),
					wrappers: ::indexmap::IndexMap::new(),
				}
			}
		}

		/// A trait for adding functionality to a `Command`.
		///
		/// This trait provides extension or hook points into the lifecycle of a `Command`. See the
		/// [crate-level doc](crate) for an overview.
		///
		/// All methods are optional, so a minimal impl may be:
		///
		/// ```rust,ignore
		/// #[derive(Debug)]
		/// pub struct YourWrapper;
		#[doc = concat!("impl ", stringify!(CommandWrapper), " for YourWrapper {}\n```")]
		pub trait CommandWrapper: ::std::fmt::Debug + Send + Sync {
			/// Called on a first instance if a second of the same type is added.
			///
			/// Only one wrapper of a given type can exist within a Wrap at a time. By default,
			/// later registrations are discarded. In some cases it is useful to merge their
			/// configuration instead. This method is called on the stored wrapper with the newly
			/// registered wrapper of the same concrete type.
			///
			/// Because `other` is `Self`, implementations can inspect or move its type-specific
			/// fields directly without downcasting.
			///
			/// Default impl: no-op.
			fn extend(&mut self, _other: Self)
			where
				Self: Sized,
			{
			}

			/// Called before the command is spawned, to mutate it as needed.
			///
			/// This is where to modify the command before it is spawned. It also gives mutable
			/// access to the wrapper instance, so state can be stored if needed. The `core`
			/// reference gives access to data from other wrappers; for example, that's how
			/// `CreationFlags` on Windows works along with `JobObject`.
			///
			/// Use the supplied `command` argument instead of `core.command()` in this hook.
			/// Default impl: no-op.
			fn pre_spawn(&mut self, _command: &mut $command, _core: &CommandWrap) -> Result<()> {
				Ok(())
			}

			/// Called after spawn, but before the child is wrapped.
			///
			/// The `core` reference gives access to data from other wrappers; for example, that's
			/// how `CreationFlags` on Windows works along with `JobObject`.
			///
			/// Default: no-op.
			/// Use the supplied `command` argument instead of `core.command()` in this hook.
			/// On Windows the framework attempts to terminate the process if a hook fails.
			fn post_spawn(&mut self, _command: &mut $command, _child: &mut $child, _core: &CommandWrap) -> Result<()> {
				Ok(())
			}

			/// Called to wrap a child into this command wrapper's child wrapper.
			///
			/// If the wrapper needs to override the methods on Child, then it should create an
			/// instance of its own type implementing `ChildWrapper` and return it here. Child wraps
			/// are _in order_: you may end up with a `Foo(Bar(Child))` or a `Bar(Foo(Child))`
			/// depending on if `.wrap(Foo).wrap(Bar)` or `.wrap(Bar).wrap(Foo)` was called.
			///
			/// The `core` reference gives access to data from other wrappers; for example, that's
			/// how `CreationFlags` on Windows works along with `JobObject`.
			///
			/// Default: no-op (ie, returns the child unchanged).
			/// The real command is available through `core.command()`. This hook consumes the
			/// child: if it returns an error or panics, it must arrange for resources it owns
			/// to be cleaned up. On Windows the framework also attempts to terminate a native
			/// process, including custom children exposing a process handle with termination
			/// and synchronization rights.
			fn wrap_child(
				&mut self,
				child: Box<dyn $childer>,
				_core: &CommandWrap,
			) -> Result<Box<dyn $childer>> {
				Ok(child)
			}
		}
	};
}

pub(crate) use Wrap;

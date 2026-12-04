//! Working with pseudo-terminals

use crate::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, PtySystem,
    SlavePty,
};
use anyhow::{bail, Error};
use filedescriptor::FileDescriptor;
use libc::{self, winsize};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::{io, mem};

pub use std::os::unix::io::RawFd;

#[derive(Default)]
pub struct UnixPtySystem {}

fn openpty(size: PtySize) -> anyhow::Result<(UnixMasterPty, UnixSlavePty)> {
    let (master, slave) = openpty_fds(size)?;
    let tty_name = tty_name(slave.as_raw_fd());
    Ok((
        UnixMasterPty {
            fd: PtyFd(master),
            took_writer: RefCell::new(false),
            tty_name,
        },
        UnixSlavePty { fd: PtyFd(slave) },
    ))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn openpty_fds(size: PtySize) -> anyhow::Result<(FileDescriptor, FileDescriptor)> {
    const FLAGS: libc::c_int = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let master_fd = unsafe { libc::posix_openpt(FLAGS) };
    if master_fd == -1 {
        return Err(io::Error::last_os_error().into());
    }
    let master = unsafe { FileDescriptor::from_raw_fd(master_fd) };
    if unsafe { libc::grantpt(master_fd) } == -1 || unsafe { libc::unlockpt(master_fd) } == -1 {
        return Err(io::Error::last_os_error().into());
    }

    let slave = PtyFd(open_linux_slave(master_fd, FLAGS)?);
    slave.resize(size)?;
    Ok((master, slave.0))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_linux_slave(master: RawFd, flags: libc::c_int) -> io::Result<FileDescriptor> {
    // Prefer opening the peer directly, even if its devpts mount isn't reachable
    // by name. Fall back to its pathname on older kernels or Android, where
    // libc does not expose the ioctl constant.
    #[cfg(target_os = "linux")]
    {
        let fd = unsafe { libc::ioctl(master, libc::TIOCGPTPEER as _, flags) };
        if fd != -1 {
            return Ok(unsafe { FileDescriptor::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) {
            return Err(err);
        }
    }

    let mut name = [0 as libc::c_char; 128];
    let status = unsafe { libc::ptsname_r(master, name.as_mut_ptr(), name.len()) };
    if status != 0 {
        return Err(if status == -1 {
            io::Error::last_os_error()
        } else {
            io::Error::from_raw_os_error(status)
        });
    }
    let fd = unsafe { libc::open(name.as_ptr(), flags) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { FileDescriptor::from_raw_fd(fd) })
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn openpty_fds(size: PtySize) -> anyhow::Result<(FileDescriptor, FileDescriptor)> {
    let mut master = -1;
    let mut slave = -1;
    let mut size = winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    };

    let result = unsafe {
        // BSDish systems may require mut pointers to some args.
        #[allow(clippy::unnecessary_mut_passed)]
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut size,
        )
    };
    if result != 0 {
        bail!("failed to openpty: {:?}", io::Error::last_os_error());
    }

    let master = unsafe { FileDescriptor::from_raw_fd(master) };
    let slave = unsafe { FileDescriptor::from_raw_fd(slave) };
    // openpty cannot atomically set these flags. Minimize the window, but
    // concurrent foreign fork/exec is not synchronized by this fallback.
    set_cloexec(master.as_raw_fd())?;
    set_cloexec(slave.as_raw_fd())?;
    Ok((master, slave))
}

impl PtySystem for UnixPtySystem {
    fn openpty(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let (master, slave) = openpty(size)?;
        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

struct PtyFd(pub FileDescriptor);
impl std::ops::Deref for PtyFd {
    type Target = FileDescriptor;
    fn deref(&self) -> &FileDescriptor {
        &self.0
    }
}
impl std::ops::DerefMut for PtyFd {
    fn deref_mut(&mut self) -> &mut FileDescriptor {
        &mut self.0
    }
}

impl Read for PtyFd {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, io::Error> {
        match self.0.read(buf) {
            Err(ref e) if e.raw_os_error() == Some(libc::EIO) => {
                // EIO indicates that the slave pty has been closed.
                // Treat this as EOF so that std::io::Read::read_to_string
                // and similar functions gracefully terminate when they
                // encounter this condition
                Ok(0)
            }
            x => x,
        }
    }
}

fn tty_name(fd: RawFd) -> Option<PathBuf> {
    let mut buf = vec![0 as std::ffi::c_char; 128];

    loop {
        let res = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };

        if res == libc::ERANGE {
            if buf.len() > 64 * 1024 {
                // on macOS, if the buf is "too big", ttyname_r can
                // return ERANGE, even though that is supposed to
                // indicate buf is "too small".
                return None;
            }
            buf.resize(buf.len() * 2, 0 as std::ffi::c_char);
            continue;
        }

        return if res == 0 {
            let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
            let osstr = OsStr::from_bytes(cstr.to_bytes());
            Some(PathBuf::from(osstr))
        } else {
            None
        };
    }
}

/// Close descriptors numbered 3 and higher by enumerating `/dev/fd`.
///
/// This legacy helper is best-effort and unsuitable for `Command::pre_exec`
/// (it allocates and can close the command's launch-error channel).
///
/// # Safety
///
/// Call only in a controlled single-threaded process where no code or owning
/// handle can use, close, or reuse the affected descriptors during or after
/// this call.
pub unsafe fn close_random_fds() {
    // Collect before closing so the directory iterator doesn't get closed
    // out from under itself.
    for fd in snapshot_fds(3) {
        unsafe { libc::close(fd) };
    }
}

fn snapshot_fds(min_fd: RawFd) -> Vec<RawFd> {
    std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
        .filter(|&fd| fd >= min_fd)
        .collect()
}

enum ExecFdCleanup {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    CloseRange,
    Sweep {
        limit: RawFd,
        above_limit: Vec<RawFd>,
    },
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn close_range_cloexec(first: libc::c_uint) -> bool {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    // Call the syscall directly so the binary does not depend on a recent libc.
    // The range flag was added in Linux 5.11, after close_range itself.
    unsafe {
        libc::syscall(
            libc::SYS_close_range,
            first,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        ) == 0
    }
}

impl ExecFdCleanup {
    fn prepare() -> Self {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // Only probe a range that cannot contain a descriptor.
        if close_range_cloexec(libc::c_uint::MAX) {
            return Self::CloseRange;
        }

        let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
        let limit = if limit > 0 && limit < RawFd::MAX as libc::c_long {
            limit as RawFd
        } else {
            3
        };
        // Open descriptors can be above a soft limit lowered since they were
        // opened. Capture those outside the sweep before fork, never in pre_exec.
        Self::Sweep {
            limit,
            above_limit: snapshot_fds(limit.max(3)),
        }
    }

    // Runs after fork: no allocation, traversal, logging, or descriptor close.
    // CLOEXEC leaves std's launch-error channel writable until exec actually
    // succeeds. The sweep is best-effort for fd numbers outside the OS limit
    // if /dev/fd is unavailable or the limit changes concurrently.
    fn apply(&self) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Self::CloseRange => {
                if close_range_cloexec(3) {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
            Self::Sweep { limit, above_limit } => {
                for fd in (3..*limit).chain(above_limit.iter().copied()) {
                    match set_cloexec(fd) {
                        Err(err) if err.raw_os_error() == Some(libc::EBADF) => {}
                        result => result?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl PtyFd {
    fn duplicate(&self) -> io::Result<OwnedFd> {
        let fd = unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn try_clone(&self) -> io::Result<Self> {
        let fd = self.duplicate()?;
        Ok(Self(unsafe {
            FileDescriptor::from_raw_fd(fd.into_raw_fd())
        }))
    }

    fn as_stdio(&self) -> io::Result<std::process::Stdio> {
        self.duplicate().map(Into::into)
    }

    fn resize(&self, size: PtySize) -> Result<(), Error> {
        let ws_size = winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };

        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &ws_size as *const _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCSWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }

        Ok(())
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let mut size: winsize = unsafe { mem::zeroed() };
        if unsafe {
            libc::ioctl(
                self.0.as_raw_fd(),
                libc::TIOCGWINSZ as _,
                &mut size as *mut _,
            )
        } != 0
        {
            bail!(
                "failed to ioctl(TIOCGWINSZ): {:?}",
                io::Error::last_os_error()
            );
        }
        Ok(PtySize {
            rows: size.ws_row,
            cols: size.ws_col,
            pixel_width: size.ws_xpixel,
            pixel_height: size.ws_ypixel,
        })
    }

    fn spawn_command(&self, builder: CommandBuilder) -> anyhow::Result<std::process::Child> {
        let configured_umask = builder.umask;

        let mut cmd = builder.as_command()?;
        let controlling_tty = builder.get_controlling_tty();
        let fd_cleanup = ExecFdCleanup::prepare();

        unsafe {
            cmd.stdin(self.as_stdio()?)
                .stdout(self.as_stdio()?)
                .stderr(self.as_stdio()?)
                .pre_exec(move || {
                    // Clean up a few things before we exec the program
                    // Clear out any potentially problematic signal
                    // dispositions that we might have inherited
                    for signo in &[
                        libc::SIGCHLD,
                        libc::SIGHUP,
                        libc::SIGINT,
                        libc::SIGQUIT,
                        libc::SIGTERM,
                        libc::SIGALRM,
                    ] {
                        libc::signal(*signo, libc::SIG_DFL);
                    }

                    let empty_set: libc::sigset_t = std::mem::zeroed();
                    libc::sigprocmask(libc::SIG_SETMASK, &empty_set, std::ptr::null_mut());

                    // Establish ourselves as a session leader.
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }

                    // Clippy wants us to explicitly cast TIOCSCTTY using
                    // type::from(), but the size and potentially signedness
                    // are system dependent, which is why we're using `as _`.
                    // Suppress this lint for this section of code.
                    #[allow(clippy::cast_lossless)]
                    if controlling_tty {
                        // Set the pty as the controlling terminal.
                        // Failure to do this means that delivery of
                        // SIGWINCH won't happen when we resize the
                        // terminal, among other undesirable effects.
                        if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                    }

                    fd_cleanup.apply()?;

                    if let Some(mask) = configured_umask {
                        libc::umask(mask);
                    }

                    Ok(())
                })
        };

        let mut child = cmd.spawn()?;

        // Ensure that we close out the slave fds that Child retains;
        // they are not what we need (we need the master side to reference
        // them) and won't work in the usual way anyway.
        // In practice these are None, but it seems best to be move them
        // out in case the behavior of Command changes in the future.
        child.stdin.take();
        child.stdout.take();
        child.stderr.take();

        Ok(child)
    }
}

/// Represents the master end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixMasterPty {
    fd: PtyFd,
    took_writer: RefCell<bool>,
    tty_name: Option<PathBuf>,
}

/// Represents the slave end of a pty.
/// The file descriptor will be closed when the Pty is dropped.
struct UnixSlavePty {
    fd: PtyFd,
}

// May run in pre_exec; keep errors as raw OS errors rather than formatting them.
fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::FD_CLOEXEC == 0
        && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Owns a Unix subprocess and synchronizes reaping with its detached killers.
///
/// External code must not reap this process by PID, including via a global
/// SIGCHLD reaper or automatic SIGCHLD reaping. The child and its killers use
/// the same underlying owned process, even if the original child is dropped.
#[derive(Debug)]
pub struct UnixChild {
    pid: u32,
    killer: UnixChildKiller,
}

impl From<std::process::Child> for UnixChild {
    fn from(child: std::process::Child) -> Self {
        Self {
            pid: child.id(),
            killer: UnixChildKiller(Arc::new(Mutex::new(UnixChildState {
                child,
                waiting: false,
            }))),
        }
    }
}

#[derive(Debug)]
struct UnixChildState {
    child: std::process::Child,
    waiting: bool,
}

#[derive(Clone, Debug)]
struct UnixChildKiller(Arc<Mutex<UnixChildState>>);

impl UnixChildKiller {
    fn lock(&self) -> io::Result<MutexGuard<'_, UnixChildState>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("Unix child lifecycle lock poisoned"))
    }
}

enum TerminationStep {
    Hangup,
    Poll,
    Kill,
}

impl TerminationStep {
    fn apply(self, child: &mut std::process::Child, waiting: bool) -> io::Result<bool> {
        // Only an unreaped child can be signaled. If wait is in progress, it
        // reserved this PID before unlocking for waitid and has not reaped it.
        // Otherwise, consult the cached status or reap under the same lock.
        if !waiting && child.try_wait()?.is_some() {
            return Ok(true);
        }

        let result = match self {
            Self::Hangup => {
                if unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGHUP) } == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(false)
                }
            }
            Self::Poll => Ok(false),
            Self::Kill => child.kill().map(|()| true),
        };
        // Some Unix kernels report ESRCH for an exited but unreaped child.
        match result {
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => Ok(true),
            result => result,
        }
    }
}

fn terminate_with_grace(
    mut apply: impl FnMut(TerminationStep) -> io::Result<bool>,
) -> io::Result<()> {
    if apply(TerminationStep::Hangup)? {
        return Ok(());
    }
    // Preserve the existing grace period and signal only this process, not
    // its group. Do not hold the child lock across sleeps.
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if apply(TerminationStep::Poll)? {
            return Ok(());
        }
    }
    apply(TerminationStep::Kill).map(|_| ())
}

pub(crate) fn terminate_std_child(child: &mut std::process::Child) -> io::Result<()> {
    terminate_with_grace(|step| step.apply(child, false))
}

impl ChildKiller for UnixChildKiller {
    fn kill(&mut self) -> io::Result<()> {
        terminate_with_grace(|step| {
            let mut state = self.lock()?;
            let waiting = state.waiting;
            step.apply(&mut state.child, waiting)
        })
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

impl ChildKiller for UnixChild {
    fn kill(&mut self) -> io::Result<()> {
        self.killer.kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        self.killer.clone_killer()
    }
}

impl Child for UnixChild {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Ok(self.killer.lock()?.child.try_wait()?.map(Into::into))
    }

    #[cfg(not(any(target_os = "redox", target_os = "cygwin")))]
    fn wait(&mut self) -> io::Result<ExitStatus> {
        {
            let mut state = self.killer.lock()?;
            if let Some(status) = state.child.try_wait()? {
                return Ok(status.into());
            }
            // Until waitid returns, no killer may reap this child. Otherwise
            // the PID could be reused before the waitid syscall starts.
            state.waiting = true;
        }

        // Wait for exit without reaping or holding the lock, so a detached
        // killer can still signal the child. Reap only with the lock held.
        let observation = wait_for_exit(self.pid);
        let mut state = self.killer.lock()?;
        state.waiting = false;
        observation?;
        state.child.wait().map(Into::into)
    }

    #[cfg(any(target_os = "redox", target_os = "cygwin"))]
    fn wait(&mut self) -> io::Result<ExitStatus> {
        // These targets do not expose waitid in libc. Poll without keeping
        // the lock during the delay so a detached killer can still run.
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn process_id(&self) -> Option<u32> {
        Some(self.pid)
    }
}

#[cfg(not(any(target_os = "redox", target_os = "cygwin")))]
fn wait_for_exit(pid: u32) -> io::Result<()> {
    let mut info = mem::MaybeUninit::<libc::siginfo_t>::uninit();
    loop {
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        } == 0
        {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl SlavePty for UnixSlavePty {
    fn spawn_command(
        &self,
        builder: CommandBuilder,
    ) -> Result<Box<dyn Child + Send + Sync>, Error> {
        Ok(Box::new(UnixChild::from(self.fd.spawn_command(builder)?)))
    }
}

impl MasterPty for UnixMasterPty {
    fn resize(&self, size: PtySize) -> Result<(), Error> {
        self.fd.resize(size)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        self.fd.get_size()
    }

    fn try_clone_reader(&self) -> Result<Box<dyn Read + Send>, Error> {
        Ok(Box::new(self.fd.try_clone()?))
    }

    fn take_writer(&self) -> Result<Box<dyn Write + Send>, Error> {
        if *self.took_writer.borrow() {
            anyhow::bail!("cannot take writer more than once");
        }
        let writer = self.fd.try_clone()?;
        *self.took_writer.borrow_mut() = true;
        Ok(Box::new(writer))
    }

    fn as_raw_fd(&self) -> Option<RawFd> {
        Some(self.fd.0.as_raw_fd())
    }

    fn tty_name(&self) -> Option<PathBuf> {
        self.tty_name.clone()
    }

    fn process_group_leader(&self) -> Option<libc::pid_t> {
        match unsafe { libc::tcgetpgrp(self.fd.0.as_raw_fd()) } {
            pid if pid > 0 => Some(pid),
            _ => None,
        }
    }

    fn get_termios(&self) -> Option<nix::sys::termios::Termios> {
        nix::sys::termios::tcgetattr(self.fd.0.as_fd()).ok()
    }
}

impl Write for PtyFd {
    fn write(&mut self, buf: &[u8]) -> Result<usize, io::Error> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> Result<(), io::Error> {
        self.0.flush()
    }
}

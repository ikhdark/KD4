//! This module implements a serial port based tty.
//! This is a bit different from the other implementations in that
//! we cannot explicitly spawn a process into the serial connection,
//! so we can only use a `CommandBuilder::new_default_prog` with the
//! `openpty` method.
//! On most (all?) systems, attempting to open multiple instances of
//! the same serial port will fail.
use crate::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtyPair, PtySize, PtySystem,
    SlavePty,
};
use anyhow::{ensure, Context};
#[cfg(unix)]
use filedescriptor::FileDescriptor;
use serial2::{CharSize, FlowControl, Parity, SerialPort, StopBits};
use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read, Result as IoResult, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

type Handle = Arc<SerialPort>;

#[derive(Debug, Default)]
struct Lifecycle {
    disconnected: Mutex<bool>,
    wake: Condvar,
}

impl Lifecycle {
    fn disconnect(&self) {
        *self.disconnected.lock().unwrap() = true;
        self.wake.notify_all();
    }

    fn record_io<T>(&self, result: IoResult<T>) -> IoResult<T> {
        if let Err(err) = &result {
            if is_disconnection(err) {
                self.disconnect();
            }
        }
        result
    }
}

fn is_disconnection(err: &io::Error) -> bool {
    if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::NotConnected) {
        return true;
    }
    #[cfg(windows)]
    {
        use winapi::shared::winerror::{ERROR_DEVICE_NOT_CONNECTED, ERROR_DEV_NOT_EXIST};
        [ERROR_DEVICE_NOT_CONNECTED, ERROR_DEV_NOT_EXIST]
            .iter()
            .any(|&code| err.raw_os_error() == Some(code as i32))
    }
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::EIO | libc::ENODEV | libc::ENXIO)
        )
    }
}

fn carrier_query_unsupported(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::Unsupported {
        return true;
    }
    #[cfg(windows)]
    {
        use winapi::shared::winerror::{
            ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED,
        };
        [
            ERROR_CALL_NOT_IMPLEMENTED,
            ERROR_INVALID_FUNCTION,
            ERROR_NOT_SUPPORTED,
        ]
        .iter()
        .any(|&code| err.raw_os_error() == Some(code as i32))
    }
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::ENOTTY | libc::ENOSYS | libc::EOPNOTSUPP)
        )
    }
}

pub struct SerialTty {
    port: OsString,
    baud: u32,
    char_size: CharSize,
    parity: Parity,
    stop_bits: StopBits,
    flow_control: FlowControl,
}

impl SerialTty {
    pub fn new<T: AsRef<OsStr> + ?Sized>(port: &T) -> Self {
        Self {
            port: port.as_ref().to_owned(),
            baud: 9600,
            char_size: CharSize::Bits8,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::XonXoff,
        }
    }

    pub fn set_baud_rate(&mut self, baud: u32) {
        self.baud = baud;
    }

    pub fn set_char_size(&mut self, char_size: CharSize) {
        self.char_size = char_size;
    }

    pub fn set_parity(&mut self, parity: Parity) {
        self.parity = parity;
    }

    pub fn set_stop_bits(&mut self, stop_bits: StopBits) {
        self.stop_bits = stop_bits;
    }

    pub fn set_flow_control(&mut self, flow_control: FlowControl) {
        self.flow_control = flow_control;
    }
}

impl PtySystem for SerialTty {
    fn openpty(&self, _size: PtySize) -> anyhow::Result<PtyPair> {
        let mut port = SerialPort::open(&self.port, self.baud)
            .with_context(|| format!("openpty on serial port {:?}", self.port))?;

        let mut settings = port.get_configuration()?;
        settings.set_raw();
        settings.set_baud_rate(self.baud)?;
        settings.set_char_size(self.char_size);
        settings.set_flow_control(self.flow_control);
        settings.set_parity(self.parity);
        settings.set_stop_bits(self.stop_bits);
        log::debug!("serial settings: {:#?}", port.get_configuration());
        port.set_configuration(&settings)?;

        // The timeout needs to be rather short because, at least on Windows,
        // a read with a long timeout will block a concurrent write from
        // happening.  In wezterm we tend to have a thread looping on read
        // while writes happen occasionally from the gui thread, and if we
        // make this timeout too long we can block the gui thread.
        port.set_read_timeout(Duration::from_millis(50))?;
        port.set_write_timeout(Duration::from_millis(50))?;

        let port: Handle = Arc::new(port);
        let lifecycle = Arc::new(Lifecycle::default());

        Ok(PtyPair {
            slave: Box::new(Slave {
                port: Arc::clone(&port),
                lifecycle: Arc::clone(&lifecycle),
            }),
            master: Box::new(Master {
                port,
                lifecycle,
                took_writer: RefCell::new(false),
            }),
        })
    }
}

struct Slave {
    port: Handle,
    lifecycle: Arc<Lifecycle>,
}

impl SlavePty for Slave {
    fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        ensure!(
            cmd.is_default_prog(),
            "can only use default prog commands with serial tty implementations"
        );
        Ok(Box::new(SerialChild {
            port: Arc::clone(&self.port),
            killer: SerialChildKiller {
                lifecycle: Arc::clone(&self.lifecycle),
                canceled: Arc::new(AtomicBool::new(false)),
            },
        }))
    }
}

/// The logical child ends on device disconnection or local cancellation.
struct SerialChild {
    port: Handle,
    killer: SerialChildKiller,
}

impl SerialChild {
    fn completed(&self, disconnected: bool) -> bool {
        disconnected || self.killer.canceled.load(Ordering::Relaxed)
    }

    fn probe_connection(&self) -> IoResult<()> {
        match self.port.read_cd() {
            // A low carrier signal is not itself disconnection.
            Ok(_) => Ok(()),
            Err(err) if is_disconnection(&err) => {
                self.killer.lifecycle.disconnect();
                Ok(())
            }
            Err(err) if carrier_query_unsupported(&err) => {
                // Some virtual serial endpoints have working I/O but no modem
                // status. On Unix, a hangup may still be visible via readiness.
                #[cfg(unix)]
                if poll_serial(self.port.as_raw_fd(), Some(Duration::ZERO))? & libc::POLLHUP != 0 {
                    self.killer.lifecycle.disconnect();
                }
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => Ok(()),
            Err(err) => Err(err),
        }
    }
}

// An anemic impl of Debug to satisfy some indirect trait bounds
impl std::fmt::Debug for SerialChild {
    fn fmt(&self, fmt: &mut std::fmt::Formatter) -> Result<(), std::fmt::Error> {
        fmt.debug_struct("SerialChild").finish()
    }
}

impl Child for SerialChild {
    fn try_wait(&mut self) -> IoResult<Option<ExitStatus>> {
        let lifecycle = &self.killer.lifecycle;
        if self.completed(*lifecycle.disconnected.lock().unwrap()) {
            return Ok(Some(ExitStatus::with_exit_code(1)));
        }

        let probe = self.probe_connection();
        if self.completed(*lifecycle.disconnected.lock().unwrap()) {
            return Ok(Some(ExitStatus::with_exit_code(1)));
        }
        probe.map(|()| None)
    }

    fn wait(&mut self) -> IoResult<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }

            // Probe immediately, then wait between probes. Device I/O and
            // cloned killers can wake us without waiting for the next probe.
            // Recheck under the mutex so a notification cannot be lost.
            let lifecycle = &self.killer.lifecycle;
            let disconnected = lifecycle.disconnected.lock().unwrap();
            drop(
                lifecycle
                    .wake
                    .wait_timeout_while(disconnected, Duration::from_secs(5), |disconnected| {
                        !self.completed(*disconnected)
                    })
                    .unwrap(),
            );
        }
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

impl ChildKiller for SerialChild {
    fn kill(&mut self) -> IoResult<()> {
        self.killer.kill()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        self.killer.clone_killer()
    }
}

#[derive(Clone, Debug)]
struct SerialChildKiller {
    lifecycle: Arc<Lifecycle>,
    canceled: Arc<AtomicBool>,
}

impl ChildKiller for SerialChildKiller {
    fn kill(&mut self) -> IoResult<()> {
        // Cancel this logical child, not the remote peer or other users of
        // the port. Serial connections have no local process to signal.
        let _disconnected = self.lifecycle.disconnected.lock().unwrap();
        self.canceled.store(true, Ordering::Relaxed);
        self.lifecycle.wake.notify_all();
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

struct Master {
    port: Handle,
    lifecycle: Arc<Lifecycle>,
    took_writer: RefCell<bool>,
}

struct MasterWriter {
    port: Handle,
    lifecycle: Arc<Lifecycle>,
}

impl Write for MasterWriter {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.lifecycle.record_io(self.port.write(buf))
    }

    fn flush(&mut self) -> IoResult<()> {
        self.lifecycle.record_io(self.port.flush())
    }
}

impl MasterPty for Master {
    fn resize(&self, _size: PtySize) -> anyhow::Result<()> {
        // Serial ports have no concept of size
        Ok(())
    }

    fn get_size(&self) -> anyhow::Result<PtySize> {
        // Serial ports have no concept of size
        Ok(PtySize::default())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        Ok(Box::new(Reader {
            // Windows serial2 handles are overlapped. Use SerialPort's read
            // rather than performing a synchronous read on a duplicate.
            #[cfg(windows)]
            port: Arc::clone(&self.port),
            #[cfg(unix)]
            fd: FileDescriptor::dup(&*self.port)?,
            lifecycle: Arc::clone(&self.lifecycle),
        }))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn std::io::Write + Send>> {
        if *self.took_writer.borrow() {
            anyhow::bail!("cannot take writer more than once");
        }
        *self.took_writer.borrow_mut() = true;
        Ok(Box::new(MasterWriter {
            port: Arc::clone(&self.port),
            lifecycle: Arc::clone(&self.lifecycle),
        }))
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<libc::pid_t> {
        // N/A: there is no local process
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<crate::unix::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<PathBuf> {
        None
    }
}

struct Reader {
    #[cfg(windows)]
    port: Handle,
    #[cfg(unix)]
    fd: FileDescriptor,
    lifecycle: Arc<Lifecycle>,
}

#[cfg(unix)]
fn poll_serial(fd: std::os::fd::RawFd, timeout: Option<Duration>) -> IoResult<libc::c_short> {
    use filedescriptor::{poll, pollfd, Error};

    let mut poll_array = [pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    loop {
        match poll(&mut poll_array, timeout) {
            Ok(_) if poll_array[0].revents & libc::POLLNVAL != 0 => {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            Ok(_) => return Ok(poll_array[0].revents),
            Err(Error::Io(err) | Error::Poll(err)) if err.kind() == ErrorKind::Interrupted => {}
            Err(Error::Io(err) | Error::Poll(err)) => return Err(err),
            Err(err) => return Err(io::Error::new(ErrorKind::Other, err)),
        }
    }
}

impl Reader {
    #[cfg(windows)]
    fn read_once(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        self.port.read(buf)
    }

    #[cfg(unix)]
    fn read_once(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        // The descriptor is nonblocking; wait before each attempt. Even if
        // hangup is reported, try to drain any bytes still queued.
        let ready = poll_serial(self.fd.as_raw_fd(), None)?;
        match self.fd.read(buf) {
            Err(err) if err.kind() == ErrorKind::WouldBlock && ready & libc::POLLHUP != 0 => Ok(0),
            Err(err) if err.kind() == ErrorKind::WouldBlock && ready & libc::POLLERR != 0 => {
                Err(io::Error::new(ErrorKind::Other, "serial readiness error"))
            }
            result => result,
        }
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        loop {
            match self.read_once(buf) {
                Ok(0) => {
                    self.lifecycle.disconnect();
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "EOF on serial port",
                    ));
                }
                Ok(size) => return Ok(size),
                Err(err)
                    if matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) =>
                {
                    continue;
                }
                // serial2 distinguishes a Windows timeout from actual EOF.
                #[cfg(windows)]
                Err(err) if err.kind() == ErrorKind::TimedOut => continue,
                Err(err) => {
                    log::error!("serial read error: {}", err);
                    return self.lifecycle.record_io(Err(err));
                }
            }
        }
    }
}

#![allow(clippy::unwrap_used)]

// This file is copied from https://github.com/wezterm/wezterm (MIT license).
// Copyright (c) 2018-Present Wez Furlong
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use crate::win::pseudo_console::PsuedoCon;
use anyhow::Context;
use anyhow::Error;
use filedescriptor::FileDescriptor;
use filedescriptor::Pipe;
use portable_pty::Child;
use portable_pty::MasterPty;
use portable_pty::PtyPair;
use portable_pty::PtySize;
use portable_pty::PtySystem;
use portable_pty::SlavePty;
use portable_pty::cmdbuilder::CommandBuilder;
use std::io;
use std::io::Read as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use winapi::um::wincon::COORD;

#[derive(Default)]
pub struct ConPtySystem {}

fn conpty_coord(cols: u16, rows: u16) -> anyhow::Result<COORD> {
    Ok(COORD {
        X: i16::try_from(cols).context("ConPTY column count exceeds 32767")?,
        Y: i16::try_from(rows).context("ConPTY row count exceeds 32767")?,
    })
}

fn create_conpty_handles(
    size: PtySize,
) -> anyhow::Result<(PsuedoCon, FileDescriptor, FileDescriptor)> {
    let coord = conpty_coord(size.cols, size.rows)?;
    let stdin = Pipe::new()?;
    let stdout = Pipe::new()?;

    let con = PsuedoCon::new(coord, stdin.read, stdout.write)?;

    Ok((con, stdin.write, stdout.read))
}

/// Raw ConPTY handles for callers that manage I/O and shutdown themselves.
///
/// On older Windows builds, closing the console can wait for pending output.
/// The caller must drain output concurrently or close every output reader
/// before dropping the console. Use the managed PTY launcher when the caller
/// cannot provide that lifecycle.
pub struct RawConPty {
    con: PsuedoCon,
    input_write: FileDescriptor,
    output_read: FileDescriptor,
}

impl RawConPty {
    pub fn new(cols: i16, rows: i16) -> anyhow::Result<Self> {
        let (con, input_write, output_read) = create_conpty_handles(PtySize {
            rows: rows as u16,
            cols: cols as u16,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        Ok(Self {
            con,
            input_write,
            output_read,
        })
    }

    /// Returns the console, input writer, and output reader, in that order.
    /// Keep draining the reader concurrently through close, or drop it and
    /// any clones before dropping the console.
    pub fn into_handles(self) -> (PsuedoCon, FileDescriptor, FileDescriptor) {
        let Self {
            con,
            input_write,
            output_read,
        } = self;
        (con, input_write, output_read)
    }
}

impl ConPtySystem {
    pub(crate) fn open_owned(
        &self,
        size: PtySize,
    ) -> anyhow::Result<(ConPtyMasterPty, ConPtySlavePty)> {
        let (con, writable, readable) = create_conpty_handles(size)?;
        Ok(Self::owned_pair(con, writable, Some(readable), size))
    }

    // The managed capture worker must be the only owner of the read endpoint:
    // on reader failure the console must see a closed pipe, not an idle clone.
    pub(crate) fn open_managed_owned(
        &self,
        size: PtySize,
    ) -> anyhow::Result<(ConPtyMasterPty, ConPtySlavePty, ConPtyCapture)> {
        let (con, writable, readable) = create_conpty_handles(size)?;
        let capture = ConPtyCapture::start(readable)?;
        let (master, slave) = Self::owned_pair(con, writable, None, size);
        Ok((master, slave, capture))
    }

    fn owned_pair(
        con: PsuedoCon,
        writable: FileDescriptor,
        readable: Option<FileDescriptor>,
        size: PtySize,
    ) -> (ConPtyMasterPty, ConPtySlavePty) {
        let master = ConPtyMasterPty {
            inner: Arc::new(Mutex::new(Inner {
                con,
                readable: readable.map(|pipe| Arc::new(Mutex::new(pipe))),
                writable: Some(writable),
                size,
            })),
        };
        let slave = ConPtySlavePty {
            inner: Arc::clone(&master.inner),
        };
        (master, slave)
    }
}

impl PtySystem for ConPtySystem {
    fn openpty(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let (master, slave) = self.open_owned(size)?;
        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

struct Inner {
    // Release our pipe reference before closing the console. A live reader can
    // still drain output; an aborted reader lets the pipe close during teardown.
    readable: Option<Arc<Mutex<FileDescriptor>>>,
    writable: Option<FileDescriptor>,
    con: PsuedoCon,
    size: PtySize,
}

impl Inner {
    pub fn resize(
        &mut self,
        num_rows: u16,
        num_cols: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> Result<(), Error> {
        self.con.resize(conpty_coord(num_cols, num_rows)?)?;
        self.size = PtySize {
            rows: num_rows,
            cols: num_cols,
            pixel_width,
            pixel_height,
        };
        Ok(())
    }
}

#[derive(Clone)]
pub struct ConPtyMasterPty {
    inner: Arc<Mutex<Inner>>,
}

pub struct ConPtySlavePty {
    inner: Arc<Mutex<Inner>>,
}

enum CaptureEvent {
    Data(Vec<u8>),
    Eof,
}

pub(crate) struct ConPtyCapture(mpsc::Receiver<CaptureEvent>);

impl ConPtyCapture {
    fn start(mut reader: FileDescriptor) -> io::Result<Self> {
        // The pipe is synchronous on both ends. Give it a single native owner,
        // outside Tokio's blocking pool, instead of polling with short tasks.
        // The bridge holds at most one extra chunk under consumer backpressure.
        let (send, receive) = mpsc::channel(1);
        std::thread::Builder::new()
            .name("codex-conpty-reader".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut scratch = [0_u8; 8_192];
                let mut capture = true;
                loop {
                    match reader.read(&mut scratch) {
                        Ok(0) => {
                            if capture {
                                let _ = send.blocking_send(CaptureEvent::Eof);
                            }
                            break;
                        }
                        Ok(n) => {
                            if capture {
                                capture = !send.is_closed()
                                    && send
                                        .blocking_send(CaptureEvent::Data(scratch[..n].to_vec()))
                                        .is_ok();
                            }
                            // Aborting capture drops the bridge, independently of an idle
                            // native read. Keep draining in this same worker until the
                            // console closes its pipe so live descendants can progress.
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self(receive))
    }

    pub(crate) fn forward(
        mut self,
        output: mpsc::Sender<Vec<u8>>,
        complete: Arc<AtomicBool>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = output.closed() => break,
                    event = self.0.recv() => event,
                };
                match event {
                    Some(CaptureEvent::Data(bytes)) => {
                        if output.send(bytes).await.is_err() {
                            break;
                        }
                    }
                    Some(CaptureEvent::Eof) => {
                        complete.store(true, Ordering::Release);
                        break;
                    }
                    // Worker failure or bridge closure is not evidence of native EOF.
                    None => break,
                }
            }
        })
    }
}

// Serialize clones so the availability check and read cannot race another reader.
// The reader owns only the output pipe, allowing ProcessHandle to close the console.
struct ConPtyReader(Arc<Mutex<FileDescriptor>>);

impl std::io::Read for ConPtyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        if buf.is_empty() {
            return Ok(0);
        }
        let mut reader = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("PTY reader lock poisoned"))?;
        let mut available = 0;
        // SAFETY: reader owns the pipe handle; available is writable DWORD storage.
        let ok = unsafe {
            winapi::um::namedpipeapi::PeekNamedPipe(
                reader.as_raw_handle().cast(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(winapi::shared::winerror::ERROR_BROKEN_PIPE as i32) {
                return Ok(0);
            }
            return Err(error);
        }
        if available == 0 {
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        let count = buf.len().min(available as usize);
        reader.read(&mut buf[..count])
    }
}

impl MasterPty for ConPtyMasterPty {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.resize(size.rows, size.cols, size.pixel_width, size.pixel_height)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let inner = self.inner.lock().unwrap();
        Ok(inner.size)
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        let inner = self.inner.lock().unwrap();
        let reader = inner
            .readable
            .as_ref()
            .context("managed ConPTY already owns the output reader")?;
        Ok(Box::new(ConPtyReader(Arc::clone(reader))))
    }

    fn take_writer(&self) -> anyhow::Result<Box<dyn std::io::Write + Send>> {
        Ok(Box::new(
            self.inner
                .lock()
                .unwrap()
                .writable
                .take()
                .ok_or_else(|| anyhow::anyhow!("writer already taken"))?,
        ))
    }
}

impl ConPtySlavePty {
    pub(crate) fn spawn_prepared(
        &self,
        command: super::pseudo_console::PreparedConPtyCommand,
        managed: &Arc<crate::ManagedRootProcess>,
        launch: &crate::managed_process::WindowsOperation,
    ) -> anyhow::Result<super::WinChild> {
        let inner = self.inner.lock().unwrap();
        inner.con.spawn_managed_command(command, managed, launch)
    }
}

impl SlavePty for ConPtySlavePty {
    fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        let inner = self.inner.lock().unwrap();
        let child = inner.con.spawn_command(cmd)?;
        Ok(Box::new(child))
    }
}

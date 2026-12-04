use crate::cmdbuilder::CommandBuilder;
use crate::win::psuedocon::PsuedoCon;
use crate::{Child, MasterPty, PtyPair, PtySize, PtySystem, SlavePty};
use anyhow::Error;
use filedescriptor::{FileDescriptor, Pipe};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::ptr;
use std::sync::{Arc, Mutex};
use winapi::shared::minwindef::BOOL;
use winapi::um::wincon::COORD;
use winapi::um::winnt::{
    PTP_CALLBACK_ENVIRON, PTP_CALLBACK_INSTANCE, PTP_WORK, PTP_WORK_CALLBACK, PVOID,
};

#[derive(Default)]
pub struct ConPtySystem {}

impl PtySystem for ConPtySystem {
    fn openpty(&self, size: PtySize) -> anyhow::Result<PtyPair> {
        let stdin = Pipe::new()?;
        let stdout = Pipe::new()?;

        let con = PsuedoCon::new(
            COORD {
                X: size.cols as i16,
                Y: size.rows as i16,
            },
            stdin.read,
            stdout.write,
        )?;

        let master = ConPtyMasterPty {
            inner: Arc::new(Mutex::new(Inner {
                writable: Some(stdin.write),
                size,
                shutdown: Shutdown::new(con, stdout.read),
            })),
        };

        let slave = ConPtySlavePty {
            inner: master.inner.clone(),
        };

        Ok(PtyPair {
            master: Box::new(master),
            slave: Box::new(slave),
        })
    }
}

struct Inner {
    writable: Option<FileDescriptor>,
    size: PtySize,
    shutdown: Shutdown,
}

struct Shutdown {
    console: Option<PsuedoCon>,
    output: Option<Arc<Mutex<OutputStream>>>,
    workers: Option<CloseWorkers>,
}

struct CloseWorkers {
    close: DeferredWork<PsuedoCon>,
    drain: DeferredWork<Arc<Mutex<OutputStream>>>,
}

impl CloseWorkers {
    fn new() -> io::Result<Self> {
        // Reserve both work objects before exposing a reader. Drop cannot
        // report activation errors, and a live PTY should not pin two threads.
        Ok(Self {
            close: DeferredWork::new(drop)?,
            drain: DeferredWork::new(drain_output)?,
        })
    }
}

// These thread-pool entrypoints are available on every Windows version that
// supports ConPTY. Only the shared work and callback types are needed from winapi.
#[link(name = "kernel32")]
extern "system" {
    fn CreateThreadpoolWork(
        callback: PTP_WORK_CALLBACK,
        context: PVOID,
        environment: PTP_CALLBACK_ENVIRON,
    ) -> PTP_WORK;
    fn SubmitThreadpoolWork(work: PTP_WORK);
    fn CloseThreadpoolWork(work: PTP_WORK);
    fn CallbackMayRunLong(instance: PTP_CALLBACK_INSTANCE) -> BOOL;
}

struct WorkContext<T> {
    value: Option<T>,
    run: fn(T),
}

struct DeferredWork<T: Send> {
    work: PTP_WORK,
    context: *mut WorkContext<T>,
}

// The unsubmitted work object and its callback context have a single owner
// and no thread affinity. Submission consumes that owner.
unsafe impl<T: Send> Send for DeferredWork<T> {}

impl<T: Send> DeferredWork<T> {
    fn new(run: fn(T)) -> io::Result<Self> {
        let context = Box::into_raw(Box::new(WorkContext { value: None, run }));
        let work =
            unsafe { CreateThreadpoolWork(Some(Self::callback), context.cast(), ptr::null_mut()) };
        if work.is_null() {
            let error = io::Error::last_os_error();
            unsafe { drop(Box::from_raw(context)) };
            return Err(error);
        }
        Ok(Self { work, context })
    }

    fn submit(self, value: T) {
        let work = self.work;
        unsafe { (*self.context).value = Some(value) };
        // After submission the sole callback owns the context. Windows
        // defers work-object destruction until outstanding callbacks return.
        std::mem::forget(self);
        unsafe {
            SubmitThreadpoolWork(work);
            CloseThreadpoolWork(work);
        }
    }

    unsafe extern "system" fn callback(
        instance: PTP_CALLBACK_INSTANCE,
        context: PVOID,
        _work: PTP_WORK,
    ) {
        // Both pipe reads and closing a console can block; tell the pool so
        // that it can schedule the other callback concurrently.
        unsafe { CallbackMayRunLong(instance) };
        let mut context = unsafe { Box::from_raw(context.cast::<WorkContext<T>>()) };
        if let Some(value) = context.value.take() {
            (context.run)(value);
        }
    }
}

impl<T: Send> Drop for DeferredWork<T> {
    fn drop(&mut self) {
        // This path has not submitted a callback, so none can access context.
        unsafe {
            CloseThreadpoolWork(self.work);
            drop(Box::from_raw(self.context));
        }
    }
}

impl Shutdown {
    fn new(console: PsuedoCon, output: FileDescriptor) -> Self {
        Self {
            console: Some(console),
            output: Some(Arc::new(Mutex::new(OutputStream {
                pipe: Some(output),
                tail: VecDeque::new(),
                error: None,
            }))),
            workers: None,
        }
    }

    fn console(&self) -> &PsuedoCon {
        self.console
            .as_ref()
            .expect("console available until shutdown")
    }

    fn reader(&mut self) -> io::Result<OutputReader> {
        if self.workers.is_none() {
            self.workers = Some(CloseWorkers::new()?);
        }
        Ok(OutputReader(Arc::clone(
            self.output
                .as_ref()
                .expect("output available until shutdown"),
        )))
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        let output = self.output.take().expect("output available until shutdown");
        if Arc::strong_count(&output) == 1 {
            // With no external readers, close the read endpoint before the
            // potentially synchronous console close.
            drop(output);
            return;
        }

        // With retained readers, close and drain concurrently. A synchronous
        // ClosePseudoConsole may wait until its final output has been drained.
        // Do not make native shutdown depend on a caller reading or dropping a
        // clone; keep the unread tail available for the caller through EOF.
        let workers = self.workers.take().expect("readers have shutdown workers");
        let console = self
            .console
            .take()
            .expect("console available until shutdown");
        workers.drain.submit(output);
        workers.close.submit(console);
    }
}

struct OutputStream {
    pipe: Option<FileDescriptor>,
    tail: VecDeque<u8>,
    error: Option<io::Error>,
}

struct OutputReader(Arc<Mutex<OutputStream>>);

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut stream = self.0.lock().unwrap();
        if !stream.tail.is_empty() {
            return stream.tail.read(buf);
        }
        if let Some(error) = stream.error.take() {
            return Err(error);
        }
        match stream.pipe.as_mut() {
            Some(pipe) => pipe.read(buf),
            None => Ok(0),
        }
    }
}

fn drain_output(output: Arc<Mutex<OutputStream>>) {
    let mut buf = [0u8; 8192];
    // After the last reader goes away, just close the endpoint.
    while Arc::strong_count(&output) > 1 {
        let mut stream = output.lock().unwrap_or_else(|error| error.into_inner());
        let Some(pipe) = stream.pipe.as_mut() else {
            return;
        };
        let error = match pipe.read(&mut buf) {
            Ok(0) => None,
            Ok(count) => match stream.tail.try_reserve(count) {
                Ok(()) => {
                    stream.tail.extend(&buf[..count]);
                    continue;
                }
                Err(error) => Some(io::Error::new(io::ErrorKind::OutOfMemory, error)),
            },
            Err(error) => Some(error),
        };
        stream.error = error;
        stream.pipe = None;
        return;
    }
}

impl Inner {
    pub fn resize(
        &mut self,
        num_rows: u16,
        num_cols: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> Result<(), Error> {
        self.shutdown.console().resize(COORD {
            X: num_cols as i16,
            Y: num_rows as i16,
        })?;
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

impl MasterPty for ConPtyMasterPty {
    fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.resize(size.rows, size.cols, size.pixel_width, size.pixel_height)
    }

    fn get_size(&self) -> Result<PtySize, Error> {
        let inner = self.inner.lock().unwrap();
        Ok(inner.size.clone())
    }

    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        let mut inner = self.inner.lock().unwrap();
        Ok(Box::new(inner.shutdown.reader()?))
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

impl SlavePty for ConPtySlavePty {
    fn spawn_command(&self, cmd: CommandBuilder) -> anyhow::Result<Box<dyn Child + Send + Sync>> {
        let inner = self.inner.lock().unwrap();
        let child = inner.shutdown.console().spawn_command(cmd)?;
        Ok(Box::new(child))
    }
}

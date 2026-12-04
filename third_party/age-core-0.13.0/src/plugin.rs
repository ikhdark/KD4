//! Common structs and constants for the age plugin system.
//!
//! These are shared between the client implementation in the `age` crate, and the plugin
//! implementations built around the `age-plugin` crate.
//!
//! Each phase admits at most 4,096 frames and 64 MiB of wire traffic in total,
//! including outgoing, ignored, grease, and terminating frames. Each frame has
//! a 64 KiB header limit (including newline) and a 16 MiB decoded-body limit.
//! On Windows, owned child pipes have a 120-second deadline for lack of I/O
//! progress. The client cannot impose a deadline on a plugin's own stdio.

use base64ct::{Base64Unpadded, Encoding};
use rand::RngExt;
use secrecy::zeroize::{Zeroize, Zeroizing};
use std::env;
use std::fmt;
use std::io::{self, Read, Write};
use std::iter;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod idle;
#[cfg(windows)]
use idle::Idle;

#[cfg(not(windows))]
struct Idle;

use crate::{
    format::{
        STANZA_BODY_BYTES_PER_LINE, STANZA_BODY_COLUMNS_PER_LINE, Stanza, grease_the_joint, read,
        write,
    },
    io::{DebugReader, DebugWriter},
};

pub const IDENTITY_V1: &str = "identity-v1";
pub const RECIPIENT_V1: &str = "recipient-v1";

const COMMAND_DONE: &str = "done";
const RESPONSE_OK: &str = "ok";
const RESPONSE_FAIL: &str = "fail";
const RESPONSE_UNSUPPORTED: &str = "unsupported";

/// An error within the plugin protocol.
#[derive(Debug)]
pub enum Error {
    Fail,
    Unsupported,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fail => write!(f, "General plugin protocol error"),
            Self::Unsupported => write!(f, "Unsupported command"),
        }
    }
}

impl std::error::Error for Error {}

/// Result type for the plugin protocol.
///
/// - The outer error indicates a problem with the IPC transport or state machine; these
///   should result in the state machine being terminated and the connection closed.
/// - The inner error indicates an error within the plugin protocol, that the recipient
///   should explicitly handle.
pub type Result<T> = io::Result<std::result::Result<T, Error>>;

type UnidirResult<A, B, C, D, E> = io::Result<(
    std::result::Result<Vec<A>, Vec<E>>,
    std::result::Result<Vec<B>, Vec<E>>,
    Option<std::result::Result<Vec<C>, Vec<E>>>,
    Option<std::result::Result<Vec<D>, Vec<E>>>,
)>;

const IO_BUFFER_SIZE: usize = 8 * 1024;
const HEADER_LIMIT: usize = 64 * 1024;
const BODY_LIMIT: usize = 16 * 1024 * 1024;
const PHASE_BYTES: usize = 64 * 1024 * 1024;
const PHASE_FRAMES: usize = 4096;
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

struct PhaseBudget {
    bytes: usize,
    frames: usize,
}

impl Default for PhaseBudget {
    fn default() -> Self {
        Self {
            bytes: PHASE_BYTES,
            frames: PHASE_FRAMES,
        }
    }
}

impl PhaseBudget {
    fn charge(&mut self, bytes: usize, frames: usize, kind: io::ErrorKind) -> io::Result<()> {
        if bytes > self.bytes || frames > self.frames {
            return Err(io::Error::new(kind, "age plugin phase budget exceeded"));
        }
        self.bytes -= bytes;
        self.frames -= frames;
        Ok(())
    }
}

type IdleRead<R> = fn(&Idle, &mut R, &mut [u8]) -> io::Result<usize>;
type IdleWrite<W> = fn(&Idle, &mut W, &[u8]) -> io::Result<usize>;

fn invalid_outbound_frame() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "age plugin frame exceeds its limit",
    )
}

// The returned fields are the exact ones counted and sent. Avoid a large
// temporary argument vector even for an oversized locally generated frame.
fn outbound_frame<'a>(
    tag: &str,
    fields: impl Iterator<Item = &'a str>,
    body_len: usize,
) -> io::Result<(Vec<&'a str>, usize)> {
    if body_len > BODY_LIMIT || tag.len() > HEADER_LIMIT - 4 {
        return Err(invalid_outbound_frame());
    }
    let mut header_len = 4 + tag.len(); // "-> " and LF
    let mut args = Vec::new();
    for field in fields {
        if field.len() >= HEADER_LIMIT - header_len {
            return Err(invalid_outbound_frame());
        }
        header_len += field.len() + 1;
        args.push(field);
    }
    write::validate_fields(tag, args.iter().copied())?;
    let full = body_len / STANZA_BODY_BYTES_PER_LINE;
    let last = body_len % STANZA_BODY_BYTES_PER_LINE;
    let wire = header_len + full * (STANZA_BODY_COLUMNS_PER_LINE + 1) + (last * 4).div_ceil(3) + 1;
    Ok((args, wire))
}

fn incomplete_response() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete response")
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid response")
}

// Grow by replacing and wiping the old allocation rather than reallocating it in place.
fn append_secret(buffer: &mut Zeroizing<Vec<u8>>, bytes: &[u8]) -> io::Result<()> {
    let needed = buffer
        .len()
        .checked_add(bytes.len())
        .ok_or_else(invalid_response)?;
    if needed > buffer.capacity() {
        let mut new = Zeroizing::new(Vec::new());
        new.try_reserve_exact(needed.max(buffer.capacity().saturating_mul(2)))
            .map_err(io::Error::other)?;
        new.extend_from_slice(buffer);
        *buffer = new;
    }
    buffer.extend_from_slice(bytes);
    Ok(())
}

struct FrameInput<R> {
    reader: R,
    buffer: Box<Zeroizing<[u8; IO_BUFFER_SIZE]>>,
    cursor: usize,
    end: usize,
    idle_read: Option<IdleRead<R>>,
}

impl<R: Read> FrameInput<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Box::new(Zeroizing::new([0; IO_BUFFER_SIZE])),
            cursor: 0,
            end: 0,
            idle_read: None,
        }
    }

    fn read_line(
        &mut self,
        idle: Option<&Idle>,
        trace_input: bool,
        mut limit: usize,
        mut append: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        loop {
            if limit == 0 {
                return Err(invalid_response());
            }
            if self.cursor == self.end {
                let result = match (idle, self.idle_read) {
                    (Some(idle), Some(read)) => read(idle, &mut self.reader, &mut self.buffer[..]),
                    _ => self.reader.read(&mut self.buffer[..]),
                };
                match result {
                    Ok(0) => return Err(incomplete_response()),
                    Ok(n) => {
                        self.cursor = 0;
                        self.end = n;
                        trace_optional(&mut trace_input.then(io::stderr), &self.buffer[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }

            let available = &mut self.buffer[self.cursor..self.end];
            let search_len = available.len().min(limit);
            let newline = available[..search_len].iter().position(|&b| b == b'\n');
            let used = newline.map_or(search_len, |n| n + 1);
            let result = append(&available[..used]);
            available[..used].zeroize();
            self.cursor += used;
            limit -= used;
            result?;

            if newline.is_some() {
                return Ok(());
            }
        }
    }

    fn discard(&mut self) {
        self.buffer[..].zeroize();
        self.cursor = 0;
        self.end = 0;
    }
}

// A short-lived writer over connection-owned storage. Never flush from Drop: after a partial
// transport failure the only valid action is closing the connection.
struct FrameOutput<'a, W, D> {
    writer: &'a mut W,
    debug: Option<D>,
    buffer: &'a mut [u8],
    pending: usize,
    idle: Option<(&'a Idle, IdleWrite<W>)>,
}

impl<W: Write, D: Write> FrameOutput<'_, W, D> {
    fn write_pipe(
        writer: &mut W,
        idle: Option<(&Idle, IdleWrite<W>)>,
        bytes: &[u8],
    ) -> io::Result<usize> {
        match idle {
            Some((idle, write)) => write(idle, writer, bytes),
            None => writer.write(bytes),
        }
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        let mut remaining = &self.buffer[..self.pending];
        let result = loop {
            if remaining.is_empty() {
                break Ok(());
            }
            match Self::write_pipe(self.writer, self.idle, remaining) {
                Ok(0) => break Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    trace_optional(&mut self.debug, &remaining[..n]);
                    remaining = &remaining[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => break Err(e),
            }
        };
        self.buffer[..self.pending].zeroize();
        self.pending = 0;
        result
    }
}

fn trace_optional(sink: &mut Option<impl Write>, bytes: &[u8]) {
    if let Some(sink) = sink {
        // Raw tracing is intentional when enabled. Diagnostic failures do not
        // alter the result of the already completed transport operation.
        let _ = sink.write_all(bytes);
    }
}

impl<W: Write, D: Write> Write for FrameOutput<'_, W, D> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.buffer.len() - self.pending {
            self.flush_pending()?;
            if bytes.len() > self.buffer.len() {
                let n = Self::write_pipe(self.writer, self.idle, bytes)?;
                trace_optional(&mut self.debug, &bytes[..n]);
                return Ok(n);
            }
        }

        let end = self.pending + bytes.len();
        self.buffer[self.pending..end].copy_from_slice(bytes);
        self.pending = end;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        // ChildStdin::flush is a no-op; all pending bytes already passed through write_pipe.
        self.writer.flush()
    }
}

impl<W, D> Drop for FrameOutput<'_, W, D> {
    fn drop(&mut self) {
        self.buffer[..self.pending].zeroize();
    }
}

struct PluginProcess {
    child: Child,
    working_dir: tempfile::TempDir,
}

impl PluginProcess {
    fn terminate(&mut self) -> io::Result<()> {
        match self.child.try_wait()? {
            Some(_) => Ok(()),
            None => match self.child.kill() {
                Ok(()) => Ok(()),
                Err(_) if self.child.try_wait()?.is_some() => Ok(()),
                Err(e) => Err(e),
            },
        }
    }

    fn wait(self, timeout: Duration) -> io::Result<ExitStatus> {
        self.wait_for_exit(timeout)
    }

    fn wait_for_exit(mut self, timeout: Duration) -> io::Result<ExitStatus> {
        // Keep the temp directory alive until the owned child has exited.
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.terminate()?;
                self.child.wait()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "age plugin did not exit",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn reap(mut self) -> io::Result<ExitStatus> {
        let result = self.child.wait();
        drop(self.working_dir);
        result
    }
}

/// A connection to a plugin binary.
pub struct Connection<R: Read, W: Write> {
    transport: Option<(FrameInput<R>, W)>,
    header: Zeroizing<Vec<u8>>,
    output_buffer: Box<Zeroizing<[u8; IO_BUFFER_SIZE]>>,
    trace: bool,
    process: Option<PluginProcess>,
    peer_done: bool,
    idle: Option<Idle>,
    idle_write: Option<IdleWrite<W>>,
    failed: bool,
    phase: PhaseBudget,
}

impl Connection<DebugReader<ChildStdout>, DebugWriter<ChildStdin>> {
    /// Starts a plugin binary with the given state machine.
    ///
    /// If the `AGEDEBUG` environment variable is set to `plugin`, then all messages sent
    /// to and from the plugin, as well as anything the plugin prints to its `stderr`,
    /// will be printed to the `stderr` of the parent process. Diagnostic write failures
    /// do not fail an otherwise successful transport operation.
    pub fn open(binary: &Path, state_machine: &str) -> io::Result<Self> {
        #[cfg(windows)]
        let idle = Some(Idle::new(IDLE_TIMEOUT)?);
        #[cfg(not(windows))]
        let idle = None;
        let working_dir = tempfile::tempdir()?;
        let debug_enabled = env::var("AGEDEBUG").map(|s| s == "plugin").unwrap_or(false);
        // The child runs in a different directory, but resolving symlinks here
        // would lose the selected invocation name.
        let child = Command::new(std::path::absolute(binary)?)
            .arg(format!("--age-plugin={state_machine}"))
            .current_dir(working_dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if debug_enabled {
                Stdio::inherit()
            } else {
                Stdio::null()
            })
            .spawn()?;
        Ok(Self::attach_child(child, working_dir, idle, debug_enabled))
    }

    fn attach_child(
        mut child: Child,
        working_dir: tempfile::TempDir,
        idle: Option<Idle>,
        trace: bool,
    ) -> Self {
        // Keep intentional diagnostic logging outside the idle I/O guard.
        let input = DebugReader::new(child.stdout.take().expect("piped stdout"), false);
        let output = DebugWriter::Off(child.stdin.take().expect("piped stdin"));

        let mut connection = Self::new(input, output);
        connection.process = Some(PluginProcess { child, working_dir });
        connection.trace = trace;
        connection.idle = idle;
        #[cfg(windows)]
        {
            connection
                .transport
                .as_mut()
                .expect("open transport")
                .0
                .idle_read = Some(|idle, input, buf| {
                let DebugReader::Off(pipe) = input else {
                    unreachable!("owned transport traces outside the pipe guard");
                };
                idle.read(pipe, buf)
            });
            connection.idle_write = Some(|idle, output, buf| {
                let DebugWriter::Off(pipe) = output else {
                    unreachable!("owned transport traces outside the pipe guard");
                };
                idle.write(pipe, buf)
            });
        }
        connection
    }

    /// Closes both pipes and waits for the plugin to exit, returning its exit status.
    ///
    /// Call only when no further protocol traffic is needed. If the plugin
    /// has not exited after 120 seconds, terminates it and reports `TimedOut`.
    /// Use [`Self::cancel`] to stop the plugin immediately.
    pub fn finish(mut self) -> io::Result<ExitStatus> {
        drop(self.transport.take());
        self.process
            .take()
            .expect("opened plugin process")
            .wait(IDLE_TIMEOUT)
    }

    /// Closes both pipes, terminates a still-running plugin, and waits for its exit.
    pub fn cancel(mut self) -> io::Result<ExitStatus> {
        drop(self.transport.take());
        self.process
            .as_mut()
            .expect("opened plugin process")
            .terminate()?;
        self.process.take().expect("opened plugin process").reap()
    }
}

impl<R: Read, W: Write> Drop for Connection<R, W> {
    fn drop(&mut self) {
        drop(self.transport.take());
        if let Some(mut process) = self.process.take() {
            if !self.peer_done {
                let _ = process.terminate();
            }
            if !matches!(process.child.try_wait(), Ok(Some(_))) {
                // A final peer 'done' permits graceful EOF-driven shutdown. Keep the
                // working directory through process exit without waiting in Drop.
                let _ = std::thread::Builder::new()
                    .name("age-plugin-reaper".into())
                    .spawn(move || process.wait(IDLE_TIMEOUT));
            }
        }
    }
}

impl Connection<io::Stdin, io::Stdout> {
    /// Initialise a connection from an age client.
    pub fn accept() -> Self {
        Self::new(io::stdin(), io::stdout())
    }
}

impl<R: Read, W: Write> Connection<R, W> {
    fn new(input: R, output: W) -> Self {
        Self {
            transport: Some((FrameInput::new(input), output)),
            header: Zeroizing::new(Vec::new()),
            output_buffer: Box::new(Zeroizing::new([0; IO_BUFFER_SIZE])),
            trace: false,
            process: None,
            peer_done: false,
            idle: None,
            idle_write: None,
            failed: false,
            phase: PhaseBudget::default(),
        }
    }

    fn ensure_open(&self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "age plugin connection has failed",
            ));
        }
        Ok(())
    }

    fn start_phase(&mut self) -> io::Result<()> {
        self.ensure_open()?;
        self.phase = PhaseBudget::default();
        Ok(())
    }

    fn fail_transport(&mut self) {
        self.failed = true;
        self.peer_done = false;
        if let Some(process) = self.process.as_mut() {
            drop(self.transport.take());
            let _ = process.terminate();
        }
    }

    fn finish_steps<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        // After an interrupted phase, the peer could still be in that phase.
        // Do not allow a new call to reset its budget.
        if result.is_err() && !self.failed && self.phase.frames != PHASE_FRAMES {
            self.fail_transport();
        }
        result
    }

    fn send<S: AsRef<str>>(
        &mut self,
        command: &str,
        metadata: &[S],
        data: &[u8],
    ) -> io::Result<()> {
        self.send_fields(command, metadata.iter().map(AsRef::as_ref), data)
    }

    fn send_fields<'a>(
        &mut self,
        command: &str,
        metadata: impl Iterator<Item = &'a str>,
        data: &[u8],
    ) -> io::Result<()> {
        self.ensure_open()?;
        let (args, wire_len) = outbound_frame(command, metadata, data.len())?;
        self.send_prepared(command, &args, data, wire_len)
    }

    fn send_prepared(
        &mut self,
        command: &str,
        args: &[&str],
        data: &[u8],
        wire_len: usize,
    ) -> io::Result<()> {
        self.ensure_open()?;
        if let Err(error) = self.phase.charge(wire_len, 1, io::ErrorKind::InvalidInput) {
            self.fail_transport();
            return Err(error);
        }
        self.peer_done = false;
        let mut output = FrameOutput {
            writer: &mut self.transport.as_mut().expect("open transport").1,
            debug: self.trace.then(io::stderr),
            buffer: &mut self.output_buffer[..],
            pending: 0,
            idle: self.idle.as_ref().zip(self.idle_write),
        };
        let result =
            cookie_factory::gen_simple(write::age_stanza(command, args, data), &mut output)
                .map_err(|e| match e {
                    cookie_factory::GenError::IoError(e) => e,
                    e => io::Error::other(format!("{e}")),
                })
                .and_then(|w| w.flush());
        drop(output);
        if result.is_err() {
            self.fail_transport();
        }
        result
    }

    // Select on the validated borrowed tag before allocating args or decoding the body.
    // Even frames not materialized for the caller must satisfy the canonical grammar.
    fn receive<T>(
        &mut self,
        select: impl FnOnce(&str) -> (T, bool),
    ) -> io::Result<(T, Option<Stanza>)> {
        self.ensure_open()?;
        self.peer_done = false;
        let input = &mut self.transport.as_mut().expect("open transport").0;
        let result = (|| {
            let phase = &mut self.phase;
            phase.charge(0, 1, io::ErrorKind::InvalidData)?;
            let idle = self.idle.as_ref();
            let trace = self.trace;
            input.read_line(idle, trace, HEADER_LIMIT, |bytes| {
                phase.charge(bytes.len(), 0, io::ErrorKind::InvalidData)?;
                append_secret(&mut self.header, bytes)
            })?;
            let (remainder, fields) =
                read::age_stanza_header(&self.header).map_err(|_| invalid_response())?;
            debug_assert!(remainder.is_empty());

            let (tag, args) = fields.split_first().expect("validated stanza header");
            let (class, keep) = select(tag);
            let mut encoded = Zeroizing::new([0; STANZA_BODY_COLUMNS_PER_LINE + 1]);
            let mut decoded = Zeroizing::new([0; STANZA_BODY_BYTES_PER_LINE]);
            let mut body = Zeroizing::new(Vec::new());
            let mut remaining_body = BODY_LIMIT;

            loop {
                let mut n = 0;
                input.read_line(idle, trace, encoded.len(), |bytes| {
                    phase.charge(bytes.len(), 0, io::ErrorKind::InvalidData)?;
                    encoded[n..n + bytes.len()].copy_from_slice(bytes);
                    n += bytes.len();
                    Ok(())
                })?;
                let line = &encoded[..n - 1]; // The final byte is the newline.
                if !read::valid_body_line(line) {
                    return Err(invalid_response());
                }
                // Valid unpadded base64 has this decoded length even when ignored.
                remaining_body =
                    remaining_body
                        .checked_sub(line.len() * 3 / 4)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "age plugin body limit exceeded",
                            )
                        })?;
                if keep {
                    let bytes = Base64Unpadded::decode(line, &mut *decoded)
                        .expect("validated stanza body line");
                    append_secret(&mut body, bytes)?;
                }

                if line.len() < STANZA_BODY_COLUMNS_PER_LINE {
                    break;
                }
            }

            Ok((
                class,
                keep.then(|| Stanza {
                    tag: (*tag).to_owned(),
                    args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                    body: std::mem::take(&mut *body),
                }),
            ))
        })();

        if self.header.capacity() > IO_BUFFER_SIZE {
            self.header = Zeroizing::new(Vec::new());
        } else {
            self.header.zeroize();
        }
        if result.is_err() {
            input.discard();
            self.fail_transport();
        }
        result
    }

    fn receive_response(&mut self) -> Result<Stanza> {
        enum Kind {
            Ok,
            Fail,
            Unsupported,
            Unexpected,
        }

        match self.receive(|tag| match tag {
            RESPONSE_OK => (Kind::Ok, true),
            RESPONSE_FAIL => (Kind::Fail, false),
            RESPONSE_UNSUPPORTED => (Kind::Unsupported, false),
            _ => (Kind::Unexpected, false),
        })? {
            (Kind::Ok, stanza) => Ok(Ok(stanza.expect("selected ok response"))),
            (Kind::Fail, _) => Ok(Err(Error::Fail)),
            (Kind::Unsupported, _) => Ok(Err(Error::Unsupported)),
            (Kind::Unexpected, _) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected plugin response",
            )),
        }
    }

    fn grease_gun(&mut self) -> impl Iterator<Item = Stanza> + use<R, W> {
        // Add 5% grease
        let mut rng = rand::rng();
        (0..2).filter_map(move |_| {
            if rng.random_range(0..100) < 5 {
                Some(grease_the_joint())
            } else {
                None
            }
        })
    }

    fn done(&mut self) -> io::Result<()> {
        self.send::<&str>(COMMAND_DONE, &[], &[])
    }

    /// Runs a unidirectional phase as the controller.
    pub fn unidir_send<P: FnOnce(UnidirSend<R, W>) -> io::Result<()>>(
        &mut self,
        phase_steps: P,
    ) -> io::Result<()> {
        self.start_phase()?;
        let result = phase_steps(UnidirSend(self));
        self.finish_steps(result)?;
        for grease in self.grease_gun() {
            self.send(&grease.tag, &grease.args, &grease.body)?;
        }
        self.done()
    }

    /// Runs a unidirectional phase as the recipient.
    ///
    /// # Arguments
    ///
    /// `command_a`, `command_b`, and (optionally) `command_c` and `command_d` are the
    /// known commands that are expected to be received. All other received commands
    /// (including grease) will be ignored.
    pub fn unidir_receive<A, B, C, D, E, F, G, H, I>(
        &mut self,
        command_a: (&str, F),
        command_b: (&str, G),
        command_c: (Option<&str>, H),
        command_d: (Option<&str>, I),
    ) -> UnidirResult<A, B, C, D, E>
    where
        F: Fn(Stanza) -> std::result::Result<A, E>,
        G: Fn(Stanza) -> std::result::Result<B, E>,
        H: Fn(Stanza) -> std::result::Result<C, E>,
        I: Fn(Stanza) -> std::result::Result<D, E>,
    {
        self.start_phase()?;
        let mut res_a = Ok(vec![]);
        let mut res_b = Ok(vec![]);
        let mut res_c = Ok(vec![]);
        let mut res_d = Ok(vec![]);

        fn validate<T, E>(
            val: std::result::Result<T, E>,
            res: &mut std::result::Result<Vec<T>, Vec<E>>,
        ) {
            // Structurally validate the stanza against this command.
            match val {
                Ok(a) => {
                    if let Ok(stanzas) = res {
                        stanzas.push(a)
                    }
                }
                Err(e) => match res {
                    Ok(_) => *res = Err(vec![e]),
                    Err(errors) => errors.push(e),
                },
            }
        }

        enum Command {
            Done,
            A,
            B,
            C,
            D,
            Ignore,
        }

        loop {
            let (command, stanza) = self.receive(|tag| {
                let command = if tag == COMMAND_DONE {
                    Command::Done
                } else if tag == command_a.0 {
                    Command::A
                } else if tag == command_b.0 {
                    Command::B
                } else if Some(tag) == command_c.0 {
                    Command::C
                } else if Some(tag) == command_d.0 {
                    Command::D
                } else {
                    Command::Ignore
                };
                let keep = !matches!(command, Command::Done | Command::Ignore);
                (command, keep)
            })?;
            let selected = || stanza.expect("selected stanza");
            match command {
                Command::Done => {
                    self.peer_done = true;
                    break;
                }
                Command::A => validate(command_a.1(selected()), &mut res_a),
                Command::B => validate(command_b.1(selected()), &mut res_b),
                Command::C => validate(command_c.1(selected()), &mut res_c),
                Command::D => validate(command_d.1(selected()), &mut res_d),
                Command::Ignore => (),
            }
        }

        Ok((
            res_a,
            res_b,
            command_c.0.map(|_| res_c),
            command_d.0.map(|_| res_d),
        ))
    }

    /// Runs a bidirectional phase as the controller.
    pub fn bidir_send<P: FnOnce(BidirSend<R, W>) -> io::Result<()>>(
        &mut self,
        phase_steps: P,
    ) -> io::Result<()> {
        self.start_phase()?;
        let result = phase_steps(BidirSend(self));
        self.finish_steps(result)?;
        for grease in self.grease_gun() {
            self.send(&grease.tag, &grease.args, &grease.body)?;
            self.receive(|_| ((), false))?;
        }
        self.done()
    }

    /// Runs a bidirectional phase as the recipient.
    pub fn bidir_receive<H>(&mut self, commands: &[&str], mut handler: H) -> io::Result<()>
    where
        H: FnMut(Stanza, Reply<R, W>) -> Response,
    {
        self.start_phase()?;
        loop {
            let (done, stanza) = self.receive(|tag| {
                let done = tag == COMMAND_DONE;
                (done, !done && commands.contains(&tag))
            })?;
            if done {
                self.peer_done = true;
                return Ok(());
            }
            if let Some(stanza) = stanza {
                let result = handler(stanza, Reply(self)).0;
                self.finish_steps(result)?;
            } else {
                self.send::<&str>(RESPONSE_UNSUPPORTED, &[], &[])?;
            }
        }
    }
}

fn nested_frame<'a>(
    command: &str,
    metadata: &'a [&'a str],
    stanza: &'a Stanza,
) -> io::Result<(Vec<&'a str>, usize)> {
    outbound_frame(
        command,
        metadata
            .iter()
            .copied()
            .chain(iter::once(stanza.tag.as_str()))
            .chain(stanza.args.iter().map(String::as_str)),
        stanza.body.len(),
    )
}

/// Actions that a controller may take during a unidirectional phase.
///
/// Grease is applied automatically.
pub struct UnidirSend<'a, R: Read, W: Write>(&'a mut Connection<R, W>);

impl<R: Read, W: Write> UnidirSend<'_, R, W> {
    /// Send a command.
    pub fn send(&mut self, command: &str, metadata: &[&str], data: &[u8]) -> io::Result<()> {
        let (args, size) = outbound_frame(command, metadata.iter().copied(), data.len())?;
        for grease in self.0.grease_gun() {
            self.0.send(&grease.tag, &grease.args, &grease.body)?;
        }
        self.0.send_prepared(command, &args, data, size)
    }

    /// Send an entire stanza.
    pub fn send_stanza(
        &mut self,
        command: &str,
        metadata: &[&str],
        stanza: &Stanza,
    ) -> io::Result<()> {
        let (args, size) = nested_frame(command, metadata, stanza)?;
        for grease in self.0.grease_gun() {
            self.0.send(&grease.tag, &grease.args, &grease.body)?;
        }
        self.0.send_prepared(command, &args, &stanza.body, size)
    }
}

/// Actions that a controller may take during a bidirectional phase.
///
/// Grease is applied automatically.
pub struct BidirSend<'a, R: Read, W: Write>(&'a mut Connection<R, W>);

impl<R: Read, W: Write> BidirSend<'_, R, W> {
    /// Send a command and receive a response.
    pub fn send(&mut self, command: &str, metadata: &[&str], data: &[u8]) -> Result<Stanza> {
        let (args, size) = outbound_frame(command, metadata.iter().copied(), data.len())?;
        for grease in self.0.grease_gun() {
            self.0.send(&grease.tag, &grease.args, &grease.body)?;
            self.0.receive(|_| ((), false))?;
        }
        self.0.send_prepared(command, &args, data, size)?;
        self.0.receive_response()
    }

    /// Send an entire stanza.
    pub fn send_stanza(
        &mut self,
        command: &str,
        metadata: &[&str],
        stanza: &Stanza,
    ) -> Result<Stanza> {
        let (args, size) = nested_frame(command, metadata, stanza)?;
        for grease in self.0.grease_gun() {
            self.0.send(&grease.tag, &grease.args, &grease.body)?;
            self.0.receive(|_| ((), false))?;
        }
        self.0.send_prepared(command, &args, &stanza.body, size)?;
        self.0.receive_response()
    }
}

/// The possible replies to a bidirectional command.
pub struct Reply<'a, R: Read, W: Write>(&'a mut Connection<R, W>);

impl<R: Read, W: Write> Reply<'_, R, W> {
    /// Reply with `ok` and optional data.
    pub fn ok(self, data: Option<&[u8]>) -> Response {
        Response(
            self.0
                .send::<&str>(RESPONSE_OK, &[], data.unwrap_or_default()),
        )
    }

    /// Reply with `ok`, metadata, and optional data.
    pub fn ok_with_metadata<S: AsRef<str>>(self, metadata: &[S], data: Option<&[u8]>) -> Response {
        Response(self.0.send(RESPONSE_OK, metadata, data.unwrap_or_default()))
    }

    /// The command failed (for example, the user failed to respond to an input request).
    pub fn fail(self) -> Response {
        Response(self.0.send::<&str>(RESPONSE_FAIL, &[], &[]))
    }
}

/// A response to a bidirectional command.
pub struct Response(io::Result<()>);

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    pub struct Pipe(Vec<u8>);

    impl Pipe {
        pub fn new() -> Arc<Mutex<Self>> {
            Arc::new(Mutex::new(Pipe(Vec::new())))
        }
    }

    pub struct PipeReader {
        pipe: Arc<Mutex<Pipe>>,
    }

    impl PipeReader {
        pub fn new(pipe: Arc<Mutex<Pipe>>) -> Self {
            PipeReader { pipe }
        }
    }

    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut pipe = self.pipe.lock().unwrap();
            let n_in = pipe.0.len();
            let n_out = buf.len();
            if n_in == 0 {
                Err(io::Error::new(io::ErrorKind::WouldBlock, ""))
            } else if n_out < n_in {
                buf.copy_from_slice(&pipe.0[..n_out]);
                pipe.0 = pipe.0.split_off(n_out);
                Ok(n_out)
            } else {
                buf[..n_in].copy_from_slice(&pipe.0);
                pipe.0.clear();
                Ok(n_in)
            }
        }
    }

    pub struct PipeWriter {
        pipe: Arc<Mutex<Pipe>>,
    }

    impl PipeWriter {
        pub fn new(pipe: Arc<Mutex<Pipe>>) -> Self {
            PipeWriter { pipe }
        }
    }

    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut pipe = self.pipe.lock().unwrap();
            pipe.0.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn encode(tag: &str, args: &[&str], body: &[u8]) -> Vec<u8> {
        cookie_factory::gen_simple(write::age_stanza(tag, args, body), Vec::new()).unwrap()
    }

    #[test]
    fn frame_receives_across_pipe_chunks_and_preserves_following_frames() {
        struct ShortReader<'a>(&'a [u8]);
        impl Read for ShortReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = buf.len().min(13);
                self.0.read(&mut buf[..n])
            }
        }

        for len in [0, 1, 2, 48, 49, 96, 1 << 20] {
            let body = vec![0xA6; len];
            let mut wire = encode("known", &["!", "~"], &body);
            wire.extend_from_slice(&encode("ignored", &["other"], &body));
            wire.extend_from_slice(&encode(COMMAND_DONE, &[], &[]));

            let mut connection = Connection::new(ShortReader(&wire), io::sink());
            let response = connection
                .unidir_receive::<_, (), (), (), (), _, _, _, _>(
                    ("known", Ok),
                    ("unexpected", |_| Err(())),
                    (None, |_| Ok(())),
                    (None, |_| Ok(())),
                )
                .unwrap();
            let mut known = response.0.unwrap();
            let stanza = known.pop().unwrap();
            assert!(known.is_empty());
            assert_eq!(stanza.args, ["!", "~"]);
            assert_eq!(stanza.body, body);
        }
    }

    #[test]
    fn canonical_validation_applies_to_ignored_frames() {
        for (body, kind) in [
            (
                &[b'A'; STANZA_BODY_COLUMNS_PER_LINE + 1][..],
                io::ErrorKind::InvalidData,
            ),
            (&b"AA="[..], io::ErrorKind::UnexpectedEof),
            (&b"AA=\n"[..], io::ErrorKind::InvalidData),
            (&b"AB\n"[..], io::ErrorKind::InvalidData),
            (&b"A\n"[..], io::ErrorKind::InvalidData),
            (&b"AAAA"[..], io::ErrorKind::UnexpectedEof),
            (
                &[b'A'; STANZA_BODY_COLUMNS_PER_LINE][..],
                io::ErrorKind::UnexpectedEof,
            ),
        ] {
            let mut wire = b"-> ignored\n".to_vec();
            wire.extend_from_slice(body);
            let mut connection = Connection::new(&wire[..], io::sink());
            let error = connection.receive(|_| ((), false)).unwrap_err();
            assert_eq!(error.kind(), kind);
        }

        let mut wire = b"-> ignored\n".to_vec();
        wire.extend_from_slice(&[b'A'; STANZA_BODY_COLUMNS_PER_LINE]);
        wire.push(b'\n');
        let mut connection = Connection::new(&wire[..], io::sink());
        assert_eq!(
            connection.receive(|_| ((), false)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof,
        );
    }

    #[test]
    fn large_receive_header_does_not_increase_retained_wipe_cost() {
        let mut wire = encode(&"x".repeat(HEADER_LIMIT - 4), &[], &[]);
        wire.extend_from_slice(&encode(COMMAND_DONE, &[], &[]));
        let mut connection = Connection::new(&wire[..], io::sink());
        assert!(connection.receive(|_| ((), false)).unwrap().1.is_none());
        assert!(connection.header.capacity() <= IO_BUFFER_SIZE);
        assert_eq!(
            connection
                .receive(|tag| (tag == COMMAND_DONE, false))
                .unwrap(),
            (true, None),
        );
        assert!(
            connection
                .transport
                .as_ref()
                .unwrap()
                .0
                .buffer
                .iter()
                .all(|&b| b == 0)
        );
    }

    #[test]
    fn invalid_nested_and_reply_metadata_write_no_bytes() {
        let mut connection = Connection::new(io::empty(), Vec::new());
        let nested = Stanza {
            tag: "has space".into(),
            args: vec![],
            body: vec![],
        };
        let error = connection
            .unidir_send(|mut phase| phase.send_stanza("test", &[], &nested))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(connection.transport.as_ref().unwrap().1.is_empty());

        let mut connection = Connection::new(&b"-> known\n\n"[..], Vec::new());
        let error = connection
            .bidir_receive(&["known"], |_, reply| reply.ok_with_metadata(&[""], None))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(connection.transport.as_ref().unwrap().1.is_empty());
    }

    #[test]
    fn bounds_headers_before_retaining_more_input_and_poison_on_failure() {
        let mut wire = encode(&"x".repeat(HEADER_LIMIT - 3), &[], &[]);
        wire.extend_from_slice(&encode("next", &[], &[]));
        let mut connection = Connection::new(&wire[..], io::sink());
        assert_eq!(
            connection.receive(|_| ((), false)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(connection.header.is_empty());
        assert_eq!(
            connection.receive(|_| ((), false)).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        let mut connection = Connection::new(io::empty(), Vec::new());
        let error = connection
            .unidir_send(|mut p| p.send(&"x".repeat(HEADER_LIMIT - 3), &[], &[]))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(connection.transport.as_ref().unwrap().1.is_empty());
    }

    #[test]
    fn phase_counts_ignored_frames_and_terminator_before_dispatch() {
        let frame = encode("ignored", &[], &[]);
        let done = encode(COMMAND_DONE, &[], &[]);
        for ignored in [PHASE_FRAMES - 1, PHASE_FRAMES] {
            let wire = frame.repeat(ignored);
            let mut connection = Connection::new((&wire[..]).chain(&done[..]), io::sink());
            let result = connection.unidir_receive::<(), (), (), (), (), _, _, _, _>(
                ("not-used", |_| panic!("ignored")),
                ("other", |_| panic!("ignored")),
                (None, |_| panic!("ignored")),
                (None, |_| panic!("ignored")),
            );
            if ignored == PHASE_FRAMES {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
                assert!(connection.failed);
            } else {
                assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn phase_wire_budget_is_shared_by_send_and_receive() {
        let wire = encode("ignored", &["test"], b"short reply");
        assert_eq!(
            outbound_frame("ignored", ["test"].into_iter(), 11)
                .unwrap()
                .1,
            wire.len()
        );
        let mut connection = Connection::new(&wire[..], Vec::new());
        let (_, known_size) = outbound_frame("known", [].into_iter(), 3).unwrap();
        connection.phase.bytes = known_size + wire.len() - 1;
        connection.send::<&str>("known", &[], b"abc").unwrap();
        assert_eq!(connection.transport.as_ref().unwrap().1.len(), known_size);
        let error = connection.receive(|_| ((), false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "age plugin phase budget exceeded");
    }

    #[test]
    fn interrupted_phase_cannot_reset_the_budget() {
        let mut connection = Connection::new(io::empty(), Vec::new());
        let error = connection
            .unidir_send(|mut phase| {
                phase.send("first", &[], b"payload")?;
                Err(io::ErrorKind::Interrupted.into())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        let error = connection.unidir_send(|_| unreachable!()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn decoded_body_limit_also_applies_to_ignored_frames() {
        let mut line = [b'A'; STANZA_BODY_COLUMNS_PER_LINE + 1];
        line[STANZA_BODY_COLUMNS_PER_LINE] = b'\n';
        let full = BODY_LIMIT / STANZA_BODY_BYTES_PER_LINE;
        let last = BODY_LIMIT % STANZA_BODY_BYTES_PER_LINE;
        // Reuse a single line as the generator instead of storing the long frame.
        for excess in [0, 1] {
            let tail = [b'A'; STANZA_BODY_COLUMNS_PER_LINE];
            let wire = (&b"-> ignored\n"[..])
                .chain(ReplayedLines {
                    line,
                    offset: 0,
                    remaining: full * line.len(),
                })
                .chain(&tail[..((last + excess) * 4).div_ceil(3)])
                .chain(&b"\n"[..]);
            let mut connection = Connection::new(wire, io::sink());
            let result = connection.receive(|_| ((), false));
            if excess == 0 {
                assert_eq!(result.unwrap(), ((), None));
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "age plugin body limit exceeded");
            }
        }

        struct ReplayedLines {
            line: [u8; STANZA_BODY_COLUMNS_PER_LINE + 1],
            offset: usize,
            remaining: usize,
        }

        impl Read for ReplayedLines {
            fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
                let n = dest.len().min(self.remaining);
                for byte in &mut dest[..n] {
                    *byte = self.line[self.offset];
                    self.offset = (self.offset + 1) % self.line.len();
                }
                self.remaining -= n;
                Ok(n)
            }
        }
    }

    #[test]
    fn coalesced_output_flushes_and_ignores_broken_diagnostics() {
        #[derive(Default)]
        struct Transport {
            bytes: Vec<u8>,
            writes: usize,
            flushes: usize,
        }
        impl Write for Transport {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        let body = vec![2; 1 << 20];
        let expected = encode("test", &["!"], &body);
        let mut connection = Connection::new(io::empty(), Transport::default());
        connection.send("test", &["!"], &body).unwrap();
        let transport = &connection.transport.as_ref().unwrap().1;
        assert_eq!(transport.bytes, expected);
        assert_eq!(transport.flushes, 1);
        assert!(transport.writes <= expected.len().div_ceil(IO_BUFFER_SIZE - 65));

        let mut buffer = [0; 8];
        let mut actual = Transport::default();
        {
            let mut output = FrameOutput {
                writer: &mut actual,
                debug: Some(Broken),
                buffer: &mut buffer,
                pending: 0,
                idle: None,
            };
            output.write_all(b"small").unwrap();
            output.write_all(b"there is a long line").unwrap();
            output.flush().unwrap();
        }
        assert_eq!(actual.bytes, b"smallthere is a long line");
        assert_eq!(actual.flushes, 1);
        assert_eq!(buffer, [0; 8]);
    }

    #[cfg(windows)]
    fn spawn_idle_fixture(working_dir: &Path) -> Child {
        // The fallback exit bounds the fixture even if cancellation fails.
        let shell = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        Command::new(shell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 10",
            ])
            .current_dir(working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn exit_deadline_reaps_non_exiting_plugin_and_cleans_up() {
        let working_dir = tempfile::tempdir().unwrap();
        let root = working_dir.path().to_owned();
        let process = PluginProcess {
            child: spawn_idle_fixture(&root),
            working_dir,
        };
        let began = Instant::now();
        let error = process.wait(Duration::from_millis(150)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(began.elapsed() < Duration::from_secs(5));
        assert!(!root.exists());
    }

    #[cfg(windows)]
    #[test]
    fn idle_timeout_closes_and_reaps_a_disposable_plugin() {
        // The process keeps both pipes open without reading or writing.
        for sending in [false, true] {
            let working_dir = tempfile::tempdir().unwrap();
            let root = working_dir.path().to_owned();
            let child = spawn_idle_fixture(&root);

            let idle = Idle::new(Duration::from_millis(150)).unwrap();
            let mut connection = Connection::attach_child(child, working_dir, Some(idle), false);
            let began = Instant::now();
            let result = if sending {
                let bytes = vec![0; 1024 * 1024];
                connection.unidir_send(|mut phase| phase.send("large-write", &[], &bytes))
            } else {
                connection.bidir_receive(&[], |_, _| unreachable!())
            };
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert!(began.elapsed() < Duration::from_secs(5));
            assert!(connection.failed && connection.transport.is_none());
            assert_eq!(
                connection
                    .bidir_receive(&[], |_, _| unreachable!())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::BrokenPipe,
            );
            assert!(!connection.cancel().unwrap().success());
            assert!(!root.exists());
        }
    }

    #[test]
    fn mock_plugin() {
        let client_to_plugin = Pipe::new();
        let plugin_to_client = Pipe::new();

        let mut client_conn = Connection::new(
            PipeReader::new(plugin_to_client.clone()),
            PipeWriter::new(client_to_plugin.clone()),
        );
        let mut plugin_conn = Connection::new(
            PipeReader::new(client_to_plugin),
            PipeWriter::new(plugin_to_client),
        );

        client_conn
            .unidir_send(|mut phase| phase.send("test", &["foo"], b"bar"))
            .unwrap();
        let stanza = plugin_conn
            .unidir_receive::<_, (), (), (), _, _, _, _, _>(
                ("test", Ok),
                ("other", |_| Err(())),
                (None, |_| Ok(())),
                (None, |_| Ok(())),
            )
            .unwrap();
        assert_eq!(
            stanza,
            (
                Ok(vec![Stanza {
                    tag: "test".to_owned(),
                    args: vec!["foo".to_owned()],
                    body: b"bar"[..].to_owned()
                }]),
                Ok(vec![]),
                None,
                None,
            )
        );
    }
}

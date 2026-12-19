use std::io::{self, BufRead, Read};

use crate::stream::raw::{InBuffer, Operation, OutBuffer};

// [ reader -> zstd ] -> output
/// Implements the [`Read`] API around an [`Operation`].
///
/// This can be used to wrap a raw in-memory operation in a read-focused API.
///
/// It can wrap either a compression or decompression operation, and pulls
/// input data from a wrapped `Read`.
pub struct Reader<R, D> {
    reader: R,
    operation: D,

    state: State,

    single_frame: bool,
    finished_frame: bool,

    // Whether the operation has consumed any input yet.
    // Until then, `!finished_frame` does not mean we are inside a frame.
    started: bool,

    // A failed fill_buf must retry the source, not run the codec on
    // empty input until it reports a no-progress error.
    needs_input: bool,

    // read_to_end may have decoded a probe before a failed reservation.
    pending_probe: Option<([u8; 32], usize)>,
}

enum State {
    // Still actively reading from the inner `Read`
    Reading,
    // We reached EOF from the inner `Read`, now flushing.
    PastEof,
    // We are fully done, nothing can be read.
    Finished,
}

impl<R, D> Reader<R, D> {
    /// Creates a new `Reader`.
    ///
    /// `reader` will be used to pull input data for the given operation.
    pub fn new(reader: R, operation: D) -> Self {
        Reader {
            reader,
            operation,
            state: State::Reading,
            single_frame: false,
            finished_frame: false,
            started: false,
            needs_input: false,
            pending_probe: None,
        }
    }

    /// Sets `self` to stop after the first decoded frame.
    pub fn set_single_frame(&mut self) {
        self.single_frame = true;
    }

    /// Returns a mutable reference to the underlying operation.
    pub fn operation_mut(&mut self) -> &mut D {
        self.needs_input = false;
        &mut self.operation
    }

    /// Returns a mutable reference to the underlying reader.
    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    /// Returns a reference to the underlying reader.
    pub fn reader(&self) -> &R {
        &self.reader
    }

    /// Returns the inner reader.
    pub fn into_inner(self) -> R {
        self.reader
    }

    fn drain_probe(&mut self, output: &mut [u8]) -> Option<usize> {
        let (bytes, len) = self.pending_probe.as_mut()?;
        let n = output.len().min(*len);
        output[..n].copy_from_slice(&bytes[..n]);
        if n == *len {
            self.pending_probe = None;
        } else {
            bytes.copy_within(n..*len, 0);
            *len -= n;
        }
        Some(n)
    }

    /// Flush any internal buffer.
    ///
    /// Returns the number of bytes written without reading any more input.
    pub fn flush(&mut self, output: &mut [u8]) -> io::Result<usize>
    where
        D: Operation,
    {
        if output.is_empty() {
            return Ok(0);
        }
        if let Some(n) = self.drain_probe(output) {
            return Ok(n);
        }

        match self.state {
            State::Reading => {
                self.needs_input = false;
                let mut dst = OutBuffer::around(output);
                self.operation.flush(&mut dst)?;
                Ok(dst.pos())
            }
            State::PastEof => self.finish_output(output),
            State::Finished => Ok(0),
        }
    }

    // EOF is known: only finish() may drain the codec from here on.
    fn finish_output(&mut self, output: &mut [u8]) -> io::Result<usize>
    where
        D: Operation,
    {
        let mut dst = OutBuffer::around(output);
        if self.operation.finish(&mut dst, self.finished_frame)? == 0 {
            self.state = State::Finished;
        }
        Ok(dst.pos())
    }
}

impl<R, D> Reader<R, D>
where
    R: BufRead,
    D: Operation,
{
    /// Consume the rest of the current frame from the underlying reader.
    ///
    /// Once all the decoded data has been read, zstd may still not have
    /// consumed the tail of the frame: it can produce the last of the output
    /// before reading the frame epilogue. The underlying reader is then left
    /// pointing somewhere inside the frame rather than just after it.
    ///
    /// This feeds zstd the input it still needs, with no room for output, so
    /// the reader ends up positioned exactly at the end of the frame.
    ///
    /// It stops there: it will not start decoding whatever follows, so a
    /// stream of concatenated frames keeps its remaining frames, and trailing
    /// non-zstd data is left untouched.
    ///
    /// This is a no-op if the current frame is already complete, or if no
    /// frame has been started yet, so it will not read from the underlying
    /// reader in those cases.
    pub fn finish_frame(&mut self) -> io::Result<()> {
        // Only pull on the reader if zstd is actually waiting for the rest of
        // a frame. Otherwise this could block on a stream - a socket, say -
        // that has nothing more to give.
        if !self.started
            || self.finished_frame
            || !matches!(self.state, State::Reading)
        {
            return Ok(());
        }

        loop {
            let bytes_read = {
                let input = fill_buf(&mut self.reader)?;
                if input.is_empty() {
                    return Ok(());
                }

                self.needs_input = false;
                let mut src = InBuffer::around(input);
                // No output space: zstd will only consume the input backing
                // the output it has already handed us, and stops at the end of
                // the frame rather than starting the next one.
                let mut dst = OutBuffer::around(&mut [][..]);

                let hint = self.operation.run(&mut src, &mut dst)?;
                if hint == 0 {
                    self.finished_frame = true;
                    if self.single_frame {
                        self.state = State::Finished;
                    }
                }

                src.pos()
            };

            self.reader.consume(bytes_read);

            // Either we reached the end of the frame, or we cannot make any
            // more progress without somewhere to put the output.
            if self.finished_frame || bytes_read == 0 {
                return Ok(());
            }
        }
    }
}
// Read and retry on Interrupted errors.
fn fill_buf<R>(reader: &mut R) -> io::Result<&[u8]>
where
    R: BufRead,
{
    // This doesn't work right now because of the borrow-checker.
    // When it can be made to compile, it would allow Reader to automatically
    // retry on `Interrupted` error.
    /*
    loop {
        match reader.fill_buf() {
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            otherwise => return otherwise,
        }
    }
    */

    // Workaround for now
    let res = reader.fill_buf()?;

    // eprintln!("Filled buffer: {:?}", res);

    Ok(res)
}

impl<R, D> Read for Reader<R, D>
where
    R: BufRead,
    D: Operation,
{
    /// Reads everything the operation produces into `buf`.
    ///
    /// The default implementation has an awkward ending: when the output
    /// happens to fill the vector exactly, it doubles the capacity and
    /// reallocates - copying everything decoded so far - then reads zero bytes
    /// and truncates back. Probing with a small stack buffer first establishes
    /// there is nothing left without paying for that. Whether the saving shows
    /// up depends on the allocator: one that can grow a large block in place
    /// makes it cheap, one that has to copy does not.
    ///
    /// This should be deleted once `Read::read_buf` is stable. std can then
    /// fill spare capacity without initializing it first, which removes both
    /// the reallocation and the zeroing this does by hand, and its version
    /// will be the better one.
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let start = buf.len();
        let mut written = start;
        loop {
            let result = if written == buf.capacity() {
                // Check for EOF before growing a full (or empty) vector.
                let mut probe = [0; 32];
                self.read(&mut probe).and_then(|n| {
                    if buf.try_reserve(n).is_err() {
                        self.pending_probe = Some((probe, n));
                        return Err(io::ErrorKind::OutOfMemory.into());
                    }
                    buf.extend_from_slice(&probe[..n]);
                    Ok(n)
                })
            } else {
                // Initialize only one block of spare capacity at a time.
                // Keep it initialized across short reads so we don't repeatedly
                // zero the same space. Bounded slices retain streaming behavior.
                if written == buf.len() {
                    let chunk = (buf.capacity() - written)
                        .min(zstd_safe::BLOCKSIZE_MAX as usize);
                    buf.resize(written + chunk, 0);
                }
                self.read(&mut buf[written..])
            };
            match result {
                Ok(0) => {
                    buf.truncate(written);
                    return Ok(written - start);
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    buf.truncate(written);
                    return Err(e);
                }
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // `Read::read` is specified to return `Ok(0)` for an empty buffer.
        // Without this, the loop below would keep asking the operation to write
        // into no space at all, until zstd gives up with a "no progress" error.
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(n) = self.drain_probe(buf) {
            return Ok(n);
        }

        // Keep trying until _something_ has been written.
        let mut first = !self.needs_input;
        loop {
            match self.state {
                State::Reading => {
                    let (bytes_read, bytes_written) = {
                        // Start with a fresh pool of un-processed data.
                        // This is the only line that can return an interruption error.
                        let input = if first {
                            // eprintln!("First run, no input coming.");
                            b""
                        } else {
                            self.needs_input = true;
                            let input = fill_buf(&mut self.reader)?;
                            self.needs_input = false;
                            input
                        };

                        // eprintln!("Input = {:?}", input);

                        // It's possible we don't have any new data to read.
                        // (In this case we may still have zstd's own buffer to clear.)
                        if !first && input.is_empty() {
                            self.state = State::PastEof;
                            continue;
                        }
                        first = false;

                        let mut src = InBuffer::around(input);
                        let mut dst = OutBuffer::around(buf);

                        // We don't want empty input (from first=true) to cause a frame
                        // re-initialization.
                        if self.finished_frame && !input.is_empty() {
                            // eprintln!("!! Reigniting !!");
                            self.operation.reinit()?;
                            self.finished_frame = false;
                        }

                        // Phase 1: feed input to the operation
                        let hint = self.operation.run(&mut src, &mut dst)?;
                        // eprintln!(
                        //     "Hint={} Just run our operation:\n In={:?}\n Out={:?}",
                        //     hint, src, dst
                        // );

                        if hint == 0 {
                            // In practice this only happens when decoding, when we just finished
                            // reading a frame.
                            self.finished_frame = true;
                            if self.single_frame {
                                self.state = State::Finished;
                            }
                        }

                        // eprintln!("Output: {:?}", dst);

                        (src.pos(), dst.pos())
                    };

                    self.reader.consume(bytes_read);
                    self.started |= bytes_read > 0;

                    if bytes_written > 0 {
                        return Ok(bytes_written);
                    }

                    // We need more data! Try again!
                }
                State::PastEof => return self.finish_output(buf),
                State::Finished => {
                    return Ok(0);
                }
            }
        }
    }
}

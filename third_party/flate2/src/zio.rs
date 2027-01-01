use crate::io;
use crate::io::{BufRead, Write};
use alloc::vec::Vec;
use core::mem;

use crate::{
    Compress, CompressError, Decompress, DecompressError, FlushCompress, FlushDecompress, Status,
};

#[derive(Debug)]
pub struct Writer<W: Write, D: Ops> {
    obj: Option<W>,
    pub data: D,
    buf: WriteBuffer,
    finished: bool,
    error: Option<D::Error>,
    buf_pos: usize,
}

pub trait Ops {
    type Error: Clone + crate::error::Error + Send + Sync + 'static;
    type Flush: Flush;
    /// Whether running out of input before `Status::StreamEnd` means the
    /// stream is incomplete, as is the case for decompression.
    const REQUIRES_STREAM_END: bool;
    fn total_in(&self) -> u64;
    fn total_out(&self) -> u64;
    fn run(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: Self::Flush,
    ) -> Result<Status, Self::Error>;
    #[cfg(feature = "any_zlib")]
    fn run_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        flush: Self::Flush,
    ) -> Result<Status, Self::Error>;
    fn flush<W: Write>(writer: &mut Writer<W, Self>) -> io::Result<()>
    where
        Self: Sized;
}

impl Ops for Compress {
    type Error = CompressError;
    type Flush = FlushCompress;
    /// Unlike decompression, compression accepts arbitrary, unframed input and
    /// creates the stream's ending with `FlushCompress::Finish`. Exhausting the
    /// input cannot indicate truncation, so `Writer::finish` keeps the encoder's
    /// existing no-more-output completion rule instead of requiring `StreamEnd`.
    const REQUIRES_STREAM_END: bool = false;
    fn total_in(&self) -> u64 {
        self.total_in()
    }
    fn total_out(&self) -> u64 {
        self.total_out()
    }
    fn run(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        self.compress(input, output, flush)
    }
    #[cfg(feature = "any_zlib")]
    fn run_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        flush: FlushCompress,
    ) -> Result<Status, CompressError> {
        self.compress_vec(input, output, flush)
    }

    fn flush<W: Write>(writer: &mut Writer<W, Self>) -> io::Result<()> {
        loop {
            writer.dump()?;
            writer.run(&[], FlushCompress::Sync)?;
            if writer.buf.len() < writer.buf.capacity() {
                return writer.dump();
            }
            // A full buffer may leave the sync flush incomplete; repeat it with fresh space.
        }
    }
}

impl Ops for Decompress {
    type Error = DecompressError;
    type Flush = FlushDecompress;
    /// Unlike compression, decompression must find the stream's ending in the
    /// supplied input; `FlushDecompress::Finish` cannot create missing bytes.
    /// Once `Writer::finish` can produce no more output, only `StreamEnd` proves
    /// the input was complete. Otherwise, it must report `UnexpectedEof`.
    const REQUIRES_STREAM_END: bool = true;
    fn total_in(&self) -> u64 {
        self.total_in()
    }
    fn total_out(&self) -> u64 {
        self.total_out()
    }
    fn run(
        &mut self,
        input: &[u8],
        output: &mut [u8],
        flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        self.decompress(input, output, flush)
    }
    #[cfg(feature = "any_zlib")]
    fn run_vec(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        flush: FlushDecompress,
    ) -> Result<Status, DecompressError> {
        self.decompress_vec(input, output, flush)
    }

    fn flush<W: Write>(writer: &mut Writer<W, Self>) -> io::Result<()> {
        writer.dump()?;
        writer.run(&[], FlushDecompress::Sync)?;

        // Decoders can leave pending output even after producing a short chunk.
        loop {
            writer.dump()?;
            if writer.finished {
                return Ok(());
            }
            let before = writer.data.total_out();
            writer.run(&[], FlushDecompress::None)?;
            if before == writer.data.total_out() && !writer.finished {
                return Ok(());
            }
        }
    }
}

pub trait Flush {
    fn none() -> Self;
    fn finish() -> Self;
}

impl Flush for FlushCompress {
    fn none() -> Self {
        FlushCompress::None
    }

    fn finish() -> Self {
        FlushCompress::Finish
    }
}

impl Flush for FlushDecompress {
    fn none() -> Self {
        FlushDecompress::None
    }

    fn finish() -> Self {
        FlushDecompress::Finish
    }
}

#[derive(Debug)]
pub enum ReadState<E> {
    Active,
    Finished,
    Failed(E),
}

fn codec_error(error: impl crate::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

pub fn read<R, D>(
    obj: &mut R,
    data: &mut D,
    state: &mut ReadState<D::Error>,
    dst: &mut [u8],
) -> io::Result<usize>
where
    R: BufRead,
    D: Ops,
{
    if dst.is_empty() {
        return Ok(0);
    }
    match state {
        ReadState::Active => {}
        ReadState::Finished => return Ok(0),
        ReadState::Failed(error) => return Err(codec_error(error.clone())),
    }

    loop {
        let (read, consumed, ret, eof);
        {
            let input = obj.fill_buf()?;
            eof = input.is_empty();
            let before_out = data.total_out();
            let before_in = data.total_in();
            let flush = if eof {
                D::Flush::finish()
            } else {
                D::Flush::none()
            };
            ret = data.run(input, dst, flush);
            read = (data.total_out() - before_out) as usize;
            consumed = (data.total_in() - before_in) as usize;
        }
        if consumed != 0 {
            obj.consume(consumed);
        }

        match ret {
            // If we haven't read any data and we haven't hit EOF yet,
            // then we need to keep asking for more data because if we
            // return that 0 bytes of data have been read then it will
            // be interpreted as EOF.
            Ok(Status::Ok | Status::BufError) if read == 0 && !eof => continue,
            // If we haven't read any data and we have hit EOF, then the
            // deflate stream is incomplete.
            Ok(Status::Ok | Status::BufError) if read == 0 && eof => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete deflate stream",
                ));
            }
            Ok(Status::StreamEnd) => {
                *state = ReadState::Finished;
                return Ok(read);
            }
            Ok(Status::Ok | Status::BufError) => return Ok(read),
            Err(error) => {
                // Report bytes already written to the caller's buffer, and
                // surface the codec failure on the next nonempty read.
                let result = if read != 0 {
                    Ok(read)
                } else {
                    Err(codec_error(error.clone()))
                };
                *state = ReadState::Failed(error);
                return result;
            }
        }
    }
}

// Keep an initialized workspace for miniz's slice API. The other backends
// write directly into spare capacity.
struct WriteBuffer {
    bytes: Vec<u8>,
    #[cfg(not(feature = "any_zlib"))]
    len: usize,
}

impl core::fmt::Debug for WriteBuffer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.bytes[..self.len()].fmt(f)
    }
}

impl WriteBuffer {
    fn new() -> Self {
        const SIZE: usize = 32 * 1024;
        Self {
            #[cfg(feature = "any_zlib")]
            bytes: Vec::with_capacity(SIZE),
            #[cfg(not(feature = "any_zlib"))]
            bytes: vec![0; SIZE],
            #[cfg(not(feature = "any_zlib"))]
            len: 0,
        }
    }

    fn capacity(&self) -> usize {
        #[cfg(feature = "any_zlib")]
        {
            self.bytes.capacity()
        }
        #[cfg(not(feature = "any_zlib"))]
        {
            self.bytes.len()
        }
    }

    fn len(&self) -> usize {
        #[cfg(feature = "any_zlib")]
        {
            self.bytes.len()
        }
        #[cfg(not(feature = "any_zlib"))]
        {
            self.len
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear(&mut self) {
        #[cfg(feature = "any_zlib")]
        self.bytes.clear();
        #[cfg(not(feature = "any_zlib"))]
        {
            self.len = 0;
        }
    }

    fn run<D: Ops>(
        &mut self,
        data: &mut D,
        input: &[u8],
        flush: D::Flush,
    ) -> Result<Status, D::Error> {
        #[cfg(feature = "any_zlib")]
        {
            data.run_vec(input, &mut self.bytes, flush)
        }
        #[cfg(not(feature = "any_zlib"))]
        {
            let before = data.total_out();
            let result = data.run(input, &mut self.bytes, flush);
            self.len = (data.total_out() - before) as usize;
            result
        }
    }
}

impl<W: Write, D: Ops> Writer<W, D> {
    pub fn new(w: W, d: D) -> Writer<W, D> {
        Writer {
            obj: Some(w),
            data: d,
            buf: WriteBuffer::new(),
            finished: false,
            error: None,
            buf_pos: 0,
        }
    }

    pub fn finish(&mut self) -> io::Result<()> {
        self.finish_inner(false)
    }

    pub(crate) fn drain(&mut self) -> io::Result<()> {
        self.finish_inner(true)
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    fn finish_inner(&mut self, allow_incomplete: bool) -> io::Result<()> {
        self.check_error()?;
        if self.finished {
            return self.dump();
        }

        loop {
            self.dump()?;

            let before = self.data.total_out();
            let status = self.run(&[], Flush::finish())?;
            if status == Status::StreamEnd {
                return self.dump();
            }
            if before == self.data.total_out() {
                // No more output and no end of stream: the input was
                // truncated, mirroring the check in `read` above.
                if D::REQUIRES_STREAM_END && !allow_incomplete {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete deflate stream",
                    ));
                }
                if !D::REQUIRES_STREAM_END {
                    self.finished = true;
                }
                return Ok(());
            }
        }
    }

    pub fn replace(&mut self, w: W) -> W {
        self.buf.clear();
        self.finished = false;
        self.error = None;
        self.buf_pos = 0;
        mem::replace(self.get_mut(), w)
    }

    pub fn get_ref(&self) -> &W {
        self.obj.as_ref().unwrap()
    }

    pub fn get_mut(&mut self) -> &mut W {
        self.obj.as_mut().unwrap()
    }

    // Note that this should only be called if the outer object is just about
    // to be consumed!
    //
    // (e.g. an implementation of `into_inner`)
    pub fn take_inner(&mut self) -> W {
        self.obj.take().unwrap()
    }

    pub fn is_present(&self) -> bool {
        self.obj.is_some()
    }

    // Returns total written bytes and status of underlying codec
    pub(crate) fn write_with_status(&mut self, buf: &[u8]) -> io::Result<(usize, Status)> {
        self.check_error()?;
        // miniz isn't guaranteed to actually write any of the buffer provided,
        // it may be in a flushing mode where it's just giving us data before
        // we're actually giving it any data. We don't want to spuriously return
        // `Ok(0)` when possible as it will cause calls to write_all() to fail.
        // As a result we execute this in a loop to ensure that we try our
        // darndest to write the data.
        loop {
            self.dump()?;

            // Gzip still has to accept its trailer after the raw inflater is
            // done. Do not reenter a finished backend to report StreamEnd.
            if D::REQUIRES_STREAM_END && self.finished {
                return Ok((0, Status::StreamEnd));
            }
            let before_in = self.data.total_in();
            let ret = self.run(buf, D::Flush::none());
            let written = (self.data.total_in() - before_in) as usize;
            let is_stream_end = matches!(ret, Ok(Status::StreamEnd));

            // Without input consumed or output to drain, retrying can loop forever.
            if !buf.is_empty()
                && written == 0
                && ret.is_ok()
                && !is_stream_end
                && !self.buf.is_empty()
            {
                continue;
            }
            return match ret {
                Ok(st) => match st {
                    Status::Ok | Status::BufError | Status::StreamEnd => Ok((written, st)),
                },
                // Write must report any input already accepted. The next
                // write, flush, or finish surfaces the sticky codec error.
                Err(_) if written != 0 => Ok((written, Status::Ok)),
                Err(error) => Err(error),
            };
        }
    }

    fn check_error(&self) -> io::Result<()> {
        match &self.error {
            None => Ok(()),
            Some(error) => Err(codec_error(error.clone())),
        }
    }

    fn run(&mut self, input: &[u8], flush: D::Flush) -> io::Result<Status> {
        debug_assert!(self.buf.is_empty());
        match self.buf.run(&mut self.data, input, flush) {
            Ok(status) => {
                self.finished = status == Status::StreamEnd;
                Ok(status)
            }
            Err(error) => {
                // Earlier successful output has been drained. Do not send
                // bytes from the failed codec call to the sink, even on Drop.
                self.buf.clear();
                let result = Err(codec_error(error.clone()));
                // A write rejected after the end of the stream leaves it complete.
                if !self.finished {
                    self.error = Some(error);
                }
                result
            }
        }
    }

    fn dump(&mut self) -> io::Result<()> {
        let obj = self
            .obj
            .as_mut()
            .expect("inner writer should only be taken when the outer writer is consumed");
        while self.buf_pos < self.buf.len() {
            let n = obj.write(&self.buf.bytes[self.buf_pos..self.buf.len()])?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.buf_pos += n;
        }
        self.buf.clear();
        self.buf_pos = 0;
        Ok(())
    }
}

impl<W: Write, D: Ops> Write for Writer<W, D> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_with_status(buf).map(|res| res.0)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_error()?;
        if self.finished {
            self.dump()?;
        } else {
            D::flush(self)?;
        }

        self.obj
            .as_mut()
            .expect("inner writer should only be taken when the outer writer is consumed")
            .flush()
    }
}

impl<W: Write, D: Ops> Drop for Writer<W, D> {
    fn drop(&mut self) {
        if self.obj.is_some() {
            let _ = self.finish();
        }
    }
}

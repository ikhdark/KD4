use flate2::{bufread, read, write, Compression, Decompress, FlushDecompress, Status};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};

const PAYLOAD: &[u8] = b"hello";

fn zlib() -> Vec<u8> {
    let mut e = write::ZlibEncoder::new(Vec::new(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.finish().unwrap()
}

fn deflate() -> Vec<u8> {
    let mut e = write::DeflateEncoder::new(Vec::new(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.finish().unwrap()
}

fn gzip() -> Vec<u8> {
    let mut e = write::GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.finish().unwrap()
}

struct Pending<'a>(&'a [u8]);

impl Read for Pending<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let mut bytes = self.fill_buf()?;
        let n = bytes.read(output)?;
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for Pending<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.0.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(self.0)
    }

    fn consume(&mut self, n: usize) {
        self.0 = &self.0[n..];
    }
}

fn check_open_reader(reader: &mut impl Read) {
    let mut out = [0; 64];
    let n = reader.read(&mut out).unwrap();
    assert_eq!(&out[..n], PAYLOAD);
    assert_eq!(reader.read(&mut out).unwrap(), 0);
    assert_eq!(reader.read(&mut out).unwrap(), 0);
}

#[test]
fn single_member_eof_does_not_wait_for_the_transport() {
    let z = zlib();
    let mut r = bufread::ZlibDecoder::new(Pending(&z));
    check_open_reader(&mut r);
    r.reset(Pending(&z));
    check_open_reader(&mut r);

    let mut r = read::ZlibDecoder::new(Pending(&z));
    check_open_reader(&mut r);
    r.reset(Pending(&z));
    check_open_reader(&mut r);

    let d = deflate();
    let mut r = bufread::DeflateDecoder::new(Pending(&d));
    check_open_reader(&mut r);
    r.reset(Pending(&d));
    check_open_reader(&mut r);
    check_open_reader(&mut read::DeflateDecoder::new(Pending(&d)));

    let g = gzip();
    let mut r = bufread::GzDecoder::new(Pending(&g));
    check_open_reader(&mut r);
    r.reset(Pending(&g));
    check_open_reader(&mut r);
    check_open_reader(&mut read::GzDecoder::new(Pending(&g)));
}

#[test]
fn frame_boundaries_and_trailers_are_preserved() {
    let mut z = zlib();
    let end = z.len();
    z.extend_from_slice(b"TAIL");
    let mut d = Decompress::new(true);
    let mut buf = [0; 64];
    assert_eq!(
        d.decompress(&z, &mut buf, FlushDecompress::None).unwrap(),
        Status::StreamEnd
    );
    assert_eq!(&buf[..d.total_out() as usize], PAYLOAD);
    assert_eq!(d.total_in() as usize, end);
    let mut reader = bufread::ZlibDecoder::new(z.as_slice());
    check_open_reader(&mut reader);
    assert_eq!(reader.into_inner(), b"TAIL");

    let mut g = gzip();
    g.extend_from_within(..);
    let expected = PAYLOAD.repeat(2);
    let mut out = Vec::new();
    bufread::MultiGzDecoder::new(g.as_slice())
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(out, expected);
    let mut w = write::MultiGzDecoder::new(Vec::new());
    w.write_all(&g).unwrap();
    assert_eq!(w.finish().unwrap(), expected);
}

#[test]
fn decoder_write_acknowledges_progress_then_reports_codec_error() {
    let mut bad = zlib();
    *bad.last_mut().unwrap() ^= 1;
    let compressed_len = bad.len();
    let mut got = Vec::new();
    {
        let mut d = write::ZlibDecoder::new(&mut got);
        bad.extend_from_slice(b"unused");
        assert_eq!(d.write(&bad).unwrap(), compressed_len);
        assert_eq!(d.total_in() as usize, compressed_len);
        assert_eq!(
            d.write(&bad[compressed_len..]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            d.try_finish().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert!(
        got.is_empty(),
        "Drop must not emit output from the failed codec call"
    );

    let mut d = write::ZlibDecoder::new(Vec::new());
    d.write_all(&bad[..compressed_len]).unwrap();
    assert_eq!(d.flush().unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        d.reset(Vec::new()).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(d.finish().unwrap_err().kind(), io::ErrorKind::InvalidInput);

    let mut d = bufread::ZlibDecoder::new(bad.as_slice());
    let mut buf = [0; 64];
    let first = d.read(&mut buf);
    if d.total_out() != 0 {
        let n = first.unwrap();
        assert_eq!(n as u64, d.total_out());
        assert_eq!(&buf[..n], PAYLOAD);
    } else {
        assert_eq!(first.unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
    let error = d.read(&mut buf).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    #[cfg(feature = "any_c_zlib")]
    assert!(
        error.to_string().contains("incorrect data check"),
        "unexpected codec error: {}",
        error
    );
    let good = zlib();
    d.reset(good.as_slice());
    check_open_reader(&mut d);
}

#[derive(Default)]
struct Sink {
    bytes: Vec<u8>,
    flushes: usize,
    fail_at: Option<usize>,
    fail_flush: bool,
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut n = bytes.len();
        if let Some(pos) = self.fail_at {
            if self.bytes.len() == pos {
                self.fail_at = None;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            n = n.min(pos - self.bytes.len());
        }
        self.bytes.extend_from_slice(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        if std::mem::take(&mut self.fail_flush) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(())
    }
}

#[test]
fn finished_encoders_flush_only_the_sink() {
    let mut e = write::ZlibEncoder::new(Sink::default(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.try_finish().unwrap();
    e.try_finish().unwrap();
    assert_eq!(e.get_ref().flushes, 0);
    e.get_mut().fail_flush = true;
    assert_eq!(e.flush().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    e.flush().unwrap();
    let s = e.finish().unwrap();
    assert_eq!(s.flushes, 2);
    assert_eq!(s.bytes, zlib());

    let mut e = write::DeflateEncoder::new(Sink::default(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.try_finish().unwrap();
    e.flush().unwrap();
    let s = e.finish().unwrap();
    assert_eq!(s.flushes, 1);
    assert_eq!(s.bytes, deflate());

    let expected = gzip();
    let mut e = write::GzEncoder::new(Sink::default(), Compression::default());
    e.write_all(PAYLOAD).unwrap();
    e.get_mut().fail_at = Some(expected.len() - 5);
    assert_eq!(
        e.try_finish().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(e.get_ref().flushes, 0);
    e.flush().unwrap();
    e.flush().unwrap();
    let s = e.finish().unwrap();
    assert_eq!(s.flushes, 2);
    assert_eq!(s.bytes, expected);
}

#[test]
fn decoder_flush_drains_buffered_plaintext_before_finish() {
    let payload = vec![b'A'; 128 * 1024];
    let mut e = write::ZlibEncoder::new(Vec::new(), Compression::fast());
    e.write_all(&payload).unwrap();
    let encoded = e.finish().unwrap();

    let mut d = write::ZlibDecoder::new(Sink::default());
    d.write_all(&encoded).unwrap();
    d.flush().unwrap();
    assert_eq!(d.get_ref().bytes, payload);
    d.try_finish().unwrap();
    d.flush().unwrap();
    let sink = d.finish().unwrap();
    assert_eq!(sink.bytes, payload);
    assert_eq!(sink.flushes, 2);
}

#[test]
fn finish_does_not_flush_a_buffered_sink_and_flush_finish_is_incomplete() {
    let mut w = write::ZlibEncoder::new(BufWriter::new(Vec::new()), Compression::default());
    w.write_all(PAYLOAD).unwrap();
    let mut sink = w.finish().unwrap();
    assert!(sink.get_ref().is_empty());
    assert_eq!(sink.buffer(), zlib());
    sink.flush().unwrap();
    assert_eq!(sink.get_ref(), &zlib());

    let mut w = write::ZlibDecoder::new(BufWriter::new(Vec::new()));
    w.write_all(&zlib()).unwrap();
    let sink = w.finish().unwrap();
    assert!(sink.get_ref().is_empty());
    assert_eq!(sink.buffer(), PAYLOAD);

    let mut w = write::ZlibEncoder::new(Sink::default(), Compression::default());
    w.write_all(PAYLOAD).unwrap();
    let mut sink = w.flush_finish().unwrap();
    assert_eq!(sink.flushes, 1);
    sink.bytes.extend_from_slice(&[0x03, 0x00]);
    let mut out = Vec::new();
    let err = read::ZlibDecoder::new(sink.bytes.as_slice())
        .read_to_end(&mut out)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(out, PAYLOAD);
}

fn check_configured_reset(encoded: &[u8], config: impl Fn() -> Decompress) {
    let mut w = write::ZlibDecoder::new_with_decompress(Vec::new(), config());
    let mut r = bufread::ZlibDecoder::new_with_decompress(encoded, config());
    let mut outer = read::ZlibDecoder::new_with_decompress_and_buf(encoded, vec![0; 7], config());
    for _ in 0..2 {
        w.write_all(encoded).unwrap();
        assert_eq!(w.reset(Vec::new()).unwrap(), PAYLOAD);
        let mut decoded = Vec::new();
        r.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, PAYLOAD);
        r.reset(encoded);
        decoded.clear();
        outer.read_to_end(&mut decoded).unwrap();
        assert_eq!(decoded, PAYLOAD);
        outer.reset(encoded);
    }
}

#[test]
fn configured_decoders_keep_their_format_on_reset() {
    let raw = deflate();
    check_configured_reset(&raw, || Decompress::new(false));
    check_configured_reset(&raw, || {
        let mut d = Decompress::new(true);
        d.reset(false);
        d
    });
    #[cfg(feature = "any_zlib")]
    {
        check_configured_reset(&gzip(), || Decompress::new_gzip(15));
        check_configured_reset(&raw, || Decompress::new_with_window_bits(false, 9));
    }
}

#[cfg(feature = "any_c_zlib")]
#[test]
fn configured_decoders_do_not_widen_the_window_on_reset() {
    use flate2::{Compress, FlushCompress};

    let mut encoded = Vec::with_capacity(128);
    let mut c = Compress::new_with_window_bits(Compression::default(), true, 9);
    assert_eq!(
        c.compress_vec(PAYLOAD, &mut encoded, FlushCompress::Finish)
            .unwrap(),
        Status::StreamEnd
    );
    let too_large = zlib();
    let config = || Decompress::new_with_window_bits(true, 9);
    check_configured_reset(&encoded, config);
    let mut w = write::ZlibDecoder::new_with_decompress(Vec::new(), config());
    w.write_all(&encoded).unwrap();
    assert_eq!(w.reset(Vec::new()).unwrap(), PAYLOAD);
    let _ = w.write_all(&too_large);
    assert!(w.finish().is_err());
}

#[test]
fn crc_noop_consume_performs_no_io() {
    use std::cell::Cell;

    struct CountEof<'a>(&'a Cell<usize>);

    impl Read for CountEof<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + 1);
            Ok(0)
        }
    }

    let reads = Cell::new(0);
    let mut r = flate2::CrcReader::new(BufReader::new(CountEof(&reads)));
    r.consume(0);
    assert_eq!(reads.get(), 0);
    assert_eq!(r.read_until(b'\n', &mut Vec::new()).unwrap(), 0);
    assert_eq!(reads.get(), 1);
    assert_eq!(r.crc().amount(), 0);

    let mut r = flate2::CrcReader::new(BufReader::new(PAYLOAD));
    let mut bytes = Vec::new();
    r.read_until(b'l', &mut bytes).unwrap();
    assert_eq!(bytes, b"hel");
    assert_eq!(r.crc().amount(), 3);
    assert_eq!(r.fill_buf().unwrap(), b"lo");
}

#[cfg(feature = "any_c_zlib")]
#[test]
fn c_level_changes_apply_with_live_output_and_keep_all_bytes() {
    use flate2::{Compress, FlushCompress};

    fn step(
        c: &mut Compress,
        input: &[u8],
        flush: FlushCompress,
        encoded: &mut Vec<u8>,
    ) -> (usize, Status) {
        let (start_in, start_out) = (c.total_in(), c.total_out());
        let mut out = [0; 7];
        let status = c.compress(input, &mut out, flush).unwrap();
        encoded.extend_from_slice(&out[..(c.total_out() - start_out) as usize]);
        ((c.total_in() - start_in) as usize, status)
    }

    for sync_first in [false, true] {
        let mut c = Compress::new(Compression::default(), true);
        let head = b"a small first block";
        let tail = vec![b'x'; 8192];
        let mut encoded = Vec::new();
        let mut head_left = head.as_slice();
        while !head_left.is_empty() {
            let (n, _) = step(&mut c, head_left, FlushCompress::None, &mut encoded);
            head_left = &head_left[n..];
        }
        if sync_first {
            let mut out = [0; 128];
            c.compress(&[], &mut out, FlushCompress::Sync).unwrap();
            encoded.extend_from_slice(&out[..c.total_out() as usize - encoded.len()]);
        }
        let orig_out = c.total_out();
        c.set_level(Compression::none()).unwrap();
        assert!(c.set_level(Compression::new(100)).is_err());
        assert_eq!(c.total_out(), orig_out);
        let mut tail_left = tail.as_slice();
        for _ in 0..4096 {
            let (n, status) = step(&mut c, tail_left, FlushCompress::Finish, &mut encoded);
            tail_left = &tail_left[n..];
            if status == Status::StreamEnd {
                break;
            }
        }
        assert!(tail_left.is_empty());
        assert_eq!(c.total_out() as usize, encoded.len());
        assert!(encoded.len() > tail.len(), "new level was not applied");
        let mut decoded = Vec::new();
        read::ZlibDecoder::new(encoded.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, [head.as_slice(), tail.as_slice()].concat());

        c.set_level(Compression::best()).unwrap();
        c.reset();
        let mut encoded = Vec::with_capacity(tail.len() + 1024);
        assert_eq!(
            c.compress_vec(&tail, &mut encoded, FlushCompress::Finish)
                .unwrap(),
            Status::StreamEnd
        );
        assert!(encoded.len() < tail.len() / 2);
    }
}

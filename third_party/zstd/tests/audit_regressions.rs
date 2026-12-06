use std::io::{self, BufRead, Read, Write};

use zstd::{
    bulk::{self, Compressor, Decompressor},
    stream::{raw, read, write, zio},
    zstd_safe,
};

// A reader that supplies a chunk without declaring EOF, so we can flush a
// still-open frame before more source input becomes available.
struct Chunks {
    input: &'static [u8],
    eof: bool,
}

impl Read for Chunks {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let mut input = self.fill_buf()?;
        let n = input.read(dst)?;
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for Chunks {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.input.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(self.input)
    }

    fn consume(&mut self, n: usize) {
        self.input = &self.input[n..];
    }
}

fn assert_frame(encoded: &[u8], expected: &[u8]) {
    assert_eq!(
        zstd_safe::find_frame_compressed_size(encoded),
        Ok(encoded.len()),
        "expected exactly one frame"
    );
    assert_eq!(zstd::decode_all(encoded).unwrap(), expected);
}

#[test]
fn slice_encoding_keeps_cursor_frames_and_size_hints() {
    let input: Vec<_> = (0..=300_000u64)
        .scan(123u64, |state, index| {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            Some(if index % 127 < 64 { b'x' } else { *state as u8 })
        })
        .collect();
    for size in [0, 1, 63, 64, 65, 131_071, 131_072, 131_073, 262_144, input.len()] {
        let bytes = &input[..size];
        for level in [-1, 0, 3, 7] {
            let candidate = zstd::stream::encode_slice(bytes, level).unwrap();
            let original = zstd::stream::encode_all(io::Cursor::new(bytes), level).unwrap();
            assert_eq!(candidate, original, "{size} bytes at level {level}");
            assert_frame(&candidate, bytes);
        }
    }
}

#[test]
fn pull_flush_reports_written_bytes_while_reading() {
    for chunk_size in [128, 1] {
        let source = Chunks {
            input: &[b'a'; 1024],
            eof: false,
        };
        let mut encoder = read::Encoder::with_buffer(source, 1).unwrap();
        let mut out = vec![0; chunk_size];
        assert_eq!(
            encoder.read(&mut out).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let n = encoder.flush(&mut out).unwrap();
        assert!(n > 0 && n <= out.len(), "reported {} bytes", n);
        let mut encoded = out[..n].to_vec();
        loop {
            let n = encoder.flush(&mut out).unwrap();
            if n == 0 {
                break;
            }
            encoded.extend_from_slice(&out[..n]);
        }

        assert_eq!(encoder.flush(&mut []).unwrap(), 0);
        encoder.get_mut().input = b"tail";
        encoder.get_mut().eof = true;
        encoder.read_to_end(&mut encoded).unwrap();
        let mut expected = vec![b'a'; 1024];
        expected.extend_from_slice(b"tail");
        assert_frame(&encoded, &expected);
    }
}

#[test]
fn pull_flush_finishes_pending_footer_once() {
    let input = b"AbcdefghAbcdefgh.";
    let mut encoder = read::Encoder::with_buffer(&input[..], 1).unwrap();
    let mut first = [0; 1];
    encoder.read_exact(&mut first).unwrap();

    let mut out = [0; 128];
    let n = encoder.flush(&mut out).unwrap();
    // Check the state independently of the flush return convention: one
    // large flush drains this short frame, so the next read must be at EOF.
    assert_eq!(encoder.read(&mut [0; 1]).unwrap(), 0);
    assert_eq!(encoder.flush(&mut [0; 1]).unwrap(), 0);
    let mut encoded = first.to_vec();
    encoded.extend_from_slice(&out[..n]);
    assert_frame(&encoded, input);
}

// Refuse to enter an unbounded loop if a regression gives a codec no space.
struct NonEmpty<T>(T);

impl<T: raw::Operation> raw::Operation for NonEmpty<T> {
    fn run<C: raw::WriteBuf + ?Sized>(
        &mut self,
        input: &mut raw::InBuffer<'_>,
        output: &mut raw::OutBuffer<'_, C>,
    ) -> io::Result<usize> {
        assert!(output.capacity() > 0);
        self.0.run(input, output)
    }

    fn flush<C: raw::WriteBuf + ?Sized>(
        &mut self,
        output: &mut raw::OutBuffer<'_, C>,
    ) -> io::Result<usize> {
        assert!(output.capacity() > 0);
        self.0.flush(output)
    }

    fn finish<C: raw::WriteBuf + ?Sized>(
        &mut self,
        output: &mut raw::OutBuffer<'_, C>,
        finished_frame: bool,
    ) -> io::Result<usize> {
        assert!(output.capacity() > 0);
        self.0.finish(output, finished_frame)
    }
}

#[test]
fn zero_capacity_writer_can_write_flush_and_finish() {
    let input = b"abc";
    let mut copy =
        zio::Writer::new_with_capacity(Vec::new(), NonEmpty(raw::NoOp), 0);
    copy.write_all(input).unwrap();
    copy.flush().unwrap();
    copy.finish().unwrap();
    assert_eq!(copy.writer(), input);

    let mut encoder = zio::Writer::with_output_buffer(
        Vec::new(),
        Vec::new(),
        NonEmpty(raw::Encoder::new(1).unwrap()),
    );
    encoder.write_all(input).unwrap();
    encoder.flush().unwrap();
    encoder.finish().unwrap();
    assert_frame(encoder.writer(), input);
}

#[test]
fn writer_discards_initial_scratch_contents() {
    let mut copy = zio::Writer::with_output_buffer(
        b"not output".to_vec(),
        Vec::new(),
        raw::NoOp,
    );
    copy.write_all(b"abc").unwrap();
    copy.finish().unwrap();
    assert_eq!(copy.writer(), b"abc");

    let mut encoder = zio::Writer::with_output_buffer(
        vec![0; 32 * 1024],
        Vec::new(),
        raw::Encoder::new(1).unwrap(),
    );
    encoder.finish().unwrap();
    assert_frame(encoder.writer(), b"");
}

#[test]
fn bulk_capacity_counts_slice_length_and_vector_capacity_respectively() {
    let input = b"abc";
    let bound = zstd::compress_bound(input.len());
    let mut slice = Vec::with_capacity(bound);
    assert!(bulk::compress_to_buffer(input, &mut slice, 1).is_err());
    slice.resize(bound, 0);
    let n = bulk::compress_to_buffer(input, &mut slice, 1).unwrap();

    let mut vector = Vec::with_capacity(bound);
    let n_vec = Compressor::new(1)
        .unwrap()
        .compress_to_buffer(input, &mut vector)
        .unwrap();
    assert_eq!(n_vec, vector.len());
    assert_eq!(&slice[..n], vector.as_slice());
    assert_frame(&vector, input);
}

#[test]
fn bulk_standard_bound_handles_concatenation_and_skippable_frames() {
    let mut encoded = bulk::compress(b"one", 1).unwrap();
    encoded.extend_from_slice(b"\x50\x2a\x4d\x18\x02\0\0\0ab");
    encoded.extend_from_slice(&bulk::compress(b"two", 1).unwrap());
    assert_eq!(Decompressor::upper_bound(&encoded), Some(6));
    assert_eq!(bulk::decompress(&encoded, 100).unwrap(), b"onetwo");
    assert!(bulk::decompress(&encoded, 5).is_err());

    encoded.push(0);
    assert_eq!(Decompressor::upper_bound(&encoded), None);
    assert!(bulk::decompress(&encoded, 100).is_err());

    // Each frame claims 2^63 bytes in its header and has one final empty
    // raw block. Header-based sizing of both frames must not wrap.
    let mut huge_size_header = b"\x28\xb5\x2f\xfd\xe0".to_vec();
    huge_size_header.extend_from_slice(&(1u64 << 63).to_le_bytes());
    huge_size_header.extend_from_slice(b"\x01\0\0");
    assert_eq!(
        zstd_safe::get_frame_content_size(&huge_size_header).unwrap(),
        Some(1u64 << 63)
    );
    let overflow = huge_size_header.repeat(2);
    assert_eq!(Decompressor::upper_bound(&overflow), None);
}

#[test]
fn bulk_unknown_size_falls_back_without_rejecting_a_valid_capacity() {
    // Unknown size, followed by many small raw blocks; the fallback bound
    // from the block count can be larger than the actual decompressed size.
    let mut encoded = b"\x28\xb5\x2f\xfd\0\0".to_vec();
    let mut body = b"\x08\0\0a".repeat(16_384);
    let end = body.len() - 4;
    body[end] = 9;
    encoded.extend_from_slice(&body);

    assert_eq!(zstd_safe::get_frame_content_size(&encoded).unwrap(), None);
    let size = 16_384;
    let bound = Decompressor::upper_bound(&encoded);
    #[cfg(feature = "experimental")]
    assert!(bound.unwrap() > size);
    #[cfg(not(feature = "experimental"))]
    assert_eq!(bound, None);
    assert_eq!(bulk::decompress(&encoded, size).unwrap(), vec![b'a'; size]);
    assert!(bulk::decompress(&encoded, size - 1).is_err());
}

#[cfg(feature = "experimental")]
#[test]
fn bulk_magicless_uses_its_configured_capacity() {
    // These bytes are both a magicless sequence and a standard skippable
    // frame. Only the magicless interpretation produces any output.
    let mut encoded = b"\x50\x2a\x4d\x18\x6b\xca\0\0".to_vec();
    encoded.extend_from_slice(&b"\x20\0\x01\0\0".repeat(10_362));
    encoded.extend_from_slice(b"\x20\x04\x21\0\0\0\0\0\0");

    let size = 6_481;
    let mut decoder = Decompressor::new().unwrap();
    assert_eq!(Decompressor::upper_bound(&encoded), Some(0));
    assert!(decoder.decompress(&encoded, size).unwrap().is_empty());

    decoder.include_magicbytes(false).unwrap();
    let mut expected = vec![0; size];
    assert_eq!(
        decoder
            .decompress_to_buffer(&encoded, &mut expected[..])
            .unwrap(),
        size
    );
    assert_eq!(decoder.decompress(&encoded, size).unwrap(), expected);

    decoder
        .set_parameter(zstd_safe::DParameter::Format(
            zstd_safe::FrameFormat::One,
        ))
        .unwrap();
    assert!(decoder.decompress(&encoded, size).unwrap().is_empty());
}

#[test]
fn bulk_uses_actual_size_and_can_disable_content_size_flag() {
    let mut c = Compressor::new(1).unwrap();
    c.set_pledged_src_size(Some(1)).unwrap();
    let input = b"abc";
    let encoded = c.compress(input).unwrap();
    assert_eq!(
        zstd_safe::get_frame_content_size(&encoded).unwrap(),
        Some(3)
    );
    assert_frame(&encoded, input);

    c.include_contentsize(false).unwrap();
    let encoded = c.compress(input).unwrap();
    assert_eq!(zstd_safe::get_frame_content_size(&encoded).unwrap(), None);
    assert_frame(&encoded, input);
}

#[test]
fn finish_frame_does_not_certify_a_truncated_checksum() {
    let input = b"AbcdefghAbcdefgh.";
    let mut encoder = write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(input).unwrap();
    let encoded = encoder.finish().unwrap();

    let mut decoder =
        read::Decoder::with_buffer(&encoded[..encoded.len() - 4]).unwrap();
    let mut recovered = vec![0; input.len()];
    decoder.read_exact(&mut recovered).unwrap();
    assert_eq!(recovered.as_slice(), input);
    decoder.finish_frame().unwrap();
    assert_eq!(
        decoder.read(&mut [0; 1]).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_frame(&encoded, input);
}

#[test]
fn raw_decode_error_is_retained_until_explicit_reset() {
    use raw::Operation as _;

    let mut decoder = raw::Decoder::new().unwrap();
    let input = b"abc";
    let mut out = [0; 32];
    let bad = [0; 32];
    let valid = bulk::compress(input, 1).unwrap();
    let first = match decoder.run_on_buffers(&bad, &mut out) {
        Err(error) => error,
        Ok(_) => panic!("invalid frame unexpectedly decoded"),
    };
    let second = match decoder.run_on_buffers(&valid, &mut out) {
        Err(error) => error,
        Ok(_) => panic!("decoder re-used without an explicit reset"),
    };
    assert_eq!(first.kind(), second.kind());
    assert_eq!(first.to_string(), second.to_string());

    decoder.reinit().unwrap();
    let status = decoder.run_on_buffers(&valid, &mut out).unwrap();
    assert_eq!(status.remaining, 0);
    assert_eq!(status.bytes_read, valid.len());
    assert_eq!(&out[..status.bytes_written], input);
}

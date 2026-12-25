//! Owns where one record ends in a streamed source, and the digest of every byte framed.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Take;

use sha2::Digest;
use sha2::Sha256;

use super::Result;
use super::err;
use crate::structured::Format;
use crate::structured::MAX_ROW_BYTES;

/// What one step over the source produced.
pub(super) enum Step {
    /// The record in `buf`, until `clear_record`.
    Record { begin: usize, end: usize, first: usize },
    /// Framing consumed input or needs more of it.
    Continue,
    End,
}

fn row_too_large() -> String {
    format!("row over {} MiB", MAX_ROW_BYTES / (1024 * 1024))
}

pub(super) struct RecordFraming<'a> {
    name: &'a str,
    format: Format,
    reader: BufReader<Take<Box<dyn Read + 'a>>>,
    hash: Sha256,
    pub(super) offset: usize,
    line: usize,
    array: bool,
    done: bool,
    comma: bool,
    quoted: bool,
    escape: bool,
    depth: i32,
    pub(super) buf: Vec<u8>,
    record_line: usize,
    record_start: usize,
}

impl<'a> RecordFraming<'a> {
    pub(super) fn new(name: &'a str, format: Format, reader: Box<dyn Read + 'a>, size: u64) -> Self {
        Self {
            name,
            format,
            reader: BufReader::new(reader.take(size)),
            hash: Sha256::new(),
            offset: 0,
            line: 1,
            array: false,
            done: false,
            comma: false,
            quoted: false,
            escape: false,
            depth: 0,
            buf: Vec::new(),
            record_line: 1,
            record_start: 0,
        }
    }

    /// Digest of the framed bytes, `offset` long.
    pub(super) fn prefix_sha256(&self) -> String {
        hex::encode(self.hash.clone().finalize())
    }

    /// False when the source ended before `size` bytes, or grew past it.
    pub(super) fn covered(&self, size: usize) -> bool {
        !(self.reader.get_ref().limit() != 0
            || self.offset > size
            || (self.format == Format::Json && self.offset != size))
    }

    pub(super) fn clear_record(&mut self) {
        self.buf.clear();
    }

    pub(super) fn step(&mut self) -> Result<Step> {
        let Self {
            name,
            format,
            reader,
            hash,
            offset,
            line,
            array,
            done,
            comma,
            quoted,
            escape,
            depth,
            buf,
            record_line,
            record_start,
        } = self;
        let old = buf.len();
        let mut delimiter = b'\n';
        if *format == Format::Json {
            delimiter = 0;
            loop {
                let chunk = reader.fill_buf().map_err(err)?;
                if chunk.is_empty() {
                    break;
                }
                let mut used = 0;
                for &b in chunk {
                    used += 1;
                    if *quoted {
                        if *escape {
                            *escape = false
                        } else if b == b'\\' {
                            *escape = true
                        } else if b == b'"' {
                            *quoted = false
                        }
                    } else if *done && !b.is_ascii_whitespace() {
                        return Err("trailing JSON".into());
                    } else if !*array
                        && *depth == 0
                        && b == b'['
                        && buf.iter().all(u8::is_ascii_whitespace)
                    {
                        *array = true;
                        delimiter = b;
                        break;
                    } else if *array && *depth == 0 && matches!(b, b',' | b']') {
                        delimiter = b;
                        break;
                    } else {
                        match b {
                            b'"' => *quoted = true,
                            b'[' | b'{' => *depth += 1,
                            b']' | b'}' => *depth -= 1,
                            _ => {}
                        }
                    }
                    buf.push(b);
                }
                reader.consume(used);
                if buf.len() > MAX_ROW_BYTES {
                    return Err(format!("JSON {}", row_too_large()));
                }
                if delimiter != 0 {
                    break;
                }
            }
        } else {
            reader
                .by_ref()
                .take((MAX_ROW_BYTES + 1 + usize::from(*format == Format::Jsonl) - buf.len()) as u64)
                .read_until(b'\n', buf)
                .map_err(err)?;
        }
        // JSONL charges the record, not LF/CRLF. Keep framing in
        // buf for the original digest, offsets and tail handling.
        let mut row_bytes = buf.len();
        if *format == Format::Jsonl && buf.ends_with(b"\n") {
            row_bytes -= if buf.ends_with(b"\r\n") { 2 } else { 1 };
        }
        if row_bytes > MAX_ROW_BYTES {
            return Err(format!("{name}:{record_line} {}", row_too_large()));
        }
        if *format != Format::Json {
            if old == buf.len() || buf.last() != Some(&b'\n') {
                return Ok(Step::End);
            }
            if matches!(*format, Format::Csv | Format::Tsv) {
                for b in &buf[old..] {
                    if *b == b'"' {
                        *quoted = !*quoted
                    }
                }
                if *quoted {
                    return Ok(Step::Continue);
                }
            }
        } else if delimiter == 0 && *array && !*done {
            return Err("unterminated JSON array".into());
        }
        hash.update(&*buf);
        let end = *offset + buf.len();
        *offset = end;
        let first = *record_line;
        let begin = *record_start;
        *line += buf.iter().filter(|&&b| b == b'\n').count();
        if *format == Format::Json && delimiter != 0 {
            hash.update([delimiter]);
            *offset += 1;
        }
        *record_line = *line;
        *record_start = *offset;
        if *format == Format::Json {
            // A final whitespace run after ']' is part of the pin.
            // Revisit the boundary check once after hashing it.
            if *done && buf.is_empty() {
                return Ok(Step::End);
            }
            if *done || delimiter == b'[' {
                buf.clear();
                return Ok(Step::Continue);
            }
            *done = delimiter == b']' || delimiter == 0;
            if *done && *array && !*comma && buf.iter().all(u8::is_ascii_whitespace) {
                buf.clear();
                return Ok(Step::Continue);
            }
            *comma = delimiter == b',';
        }
        Ok(Step::Record { begin, end, first })
    }
}

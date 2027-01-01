//! Ordered, one-level manifest of immutable zstd blocks. The enclosing reference
//! continues to authenticate the complete original JSON byte stream.
use super::*;

pub(super) const KEY: &str = "replay_chunks_v1";
pub(super) const SUFFIX: &str = "replay-zst";
const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const SMALL_BLOCK_REGION: usize = 4 * MIB;
const MAX_BLOCK: usize = 16 * MIB;
const MAX_STORED: usize = MAX_BLOCK + MIB;
const MAX_BLOCKS: usize = 90;
pub(super) type Block = (String, usize, usize);

pub(super) fn manifest(payload: &serde_json::Value) -> io::Result<Option<Vec<Block>>> {
    let Some(value) = payload.get(KEY) else {
        return Ok(None);
    };
    let invalid = || io::Error::other("invalid chunked replay reference");
    let blocks = <Vec<Block> as serde::Deserialize>::deserialize(value)?;
    let bytes = payload["bytes"].as_u64().ok_or_else(invalid)?;
    if !valid_manifest(&blocks, bytes) {
        return Err(invalid());
    }
    Ok(Some(blocks))
}

pub(super) fn valid_manifest(blocks: &[Block], bytes: u64) -> bool {
    bytes <= MAX_PAYLOAD_BYTES
        && !blocks.is_empty()
        && blocks.len() <= MAX_BLOCKS
        && blocks.iter().all(|(hash, stored, raw)| {
            valid_hash(hash)
                && (1..=MAX_BLOCK).contains(raw)
                && (1..=MAX_STORED).contains(stored)
        })
        && blocks.iter().map(|b| b.2 as u64).sum::<u64>() == bytes
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

const fn gear() -> [u64; 256] {
    let mut table = [0; 256];
    let mut x = 0x92d68ca2f4823467_u64;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        table[i] = x;
        i += 1;
    }
    table
}
const GEAR: [u64; 256] = gear();
/// A byte leaves the hash after this many shifts.
const HASH_REACH: usize = u64::BITS as usize;

pub(super) fn store(
    path: &Path,
    item: &impl serde::Serialize,
    kind: &str,
    timestamp: serde_json::Value,
    format: serde_json::Value,
) -> io::Result<Option<Vec<u8>>> {
    let mut sink = Sink {
        path,
        raw: Vec::new(),
        compressor: None,
        pending: Vec::new(),
        blocks: Vec::new(),
        emitted: 0,
        rolling: 0,
        lowest: u64::MAX,
        cut: 0,
    };
    let (bytes, sha) = {
        let mut guard = PayloadWriter::new(io::BufWriter::new(&mut sink));
        let serialized = serde_json::to_writer(&mut guard, item);
        if guard.limit_reached {
            return Ok(None);
        }
        serialized?;
        guard.flush()?;
        let bytes = guard.bytes;
        let sha = hex::encode(guard.hasher.finalize());
        (bytes, sha)
    };
    if sink.emitted == 0 && sink.raw.len() < 128 * KIB {
        publish_payload(path, &sha, bytes, || stage_bytes(path, &sink.raw))?;
        return payload_reference(
            sha,
            bytes,
            kind.into(),
            Some(timestamp),
            Some(format),
            None,
        )
        .map(Some);
    }
    sink.finish()?;
    let mut line = serde_json::to_vec(&serde_json::json!({
        "timestamp": timestamp, "format_version": format, "type": KIND,
        "payload": {"item_type":kind, "bytes":bytes, "sha256":sha,
                    "replay_chunks_v1":sink.blocks}
    }))?;
    line.push(b'\n');
    if line.len() >= INLINE_BYTES {
        return Err(io::Error::other("chunked replay reference too large"));
    }
    Ok(Some(line))
}

fn stage_bytes(path: &Path, bytes: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let directory = root(path);
    std::fs::create_dir_all(&directory)?;
    let mut temp = payload_stage(&directory)?;
    temp.write_all(bytes)?;
    Ok(temp)
}

struct Sink<'a> {
    path: &'a Path,
    raw: Vec<u8>,
    compressor: Option<zstd::bulk::Compressor<'static>>,
    pending: Vec<(Block, Vec<u8>)>,
    blocks: Vec<Block>,
    emitted: usize,
    rolling: u64,
    /// The lowest hash seen where `raw` may be cut, and the length up to it.
    lowest: u64,
    cut: usize,
}

impl Sink<'_> {
    /// Increasing minima keep even a 256 MiB body's complete manifest
    /// within the existing index-line bound, without a second pass.
    fn minimum(&self) -> usize {
        match self.emitted {
            n if n < SMALL_BLOCK_REGION => 128 * KIB,
            n if n < 32 * MIB => MIB,
            _ => 8 * MIB,
        }
    }

    /// Cut where the hash is lowest between the minimum and twice that, not at
    /// the first hash below a bound. Each request repeats most of the last one
    /// at other offsets: windows that overlap agree on the lowest hash, so the
    /// blocks line up again soon after a change and are stored only once.
    fn scan(&mut self, added: usize) {
        let minimum = self.minimum();
        let start = added.max(minimum - HASH_REACH);
        let (mut rolling, mut lowest, mut cut) = (self.rolling, self.lowest, self.cut);
        for (index, &byte) in self.raw.iter().enumerate().skip(start) {
            rolling = (rolling << 1).wrapping_add(GEAR[byte as usize]);
            if rolling < lowest && index >= minimum {
                (lowest, cut) = (rolling, index + 1);
            }
        }
        (self.rolling, self.lowest, self.cut) = (rolling, lowest, cut);
    }

    fn finish(&mut self) -> io::Result<()> {
        // What precedes the cut is likely to return in the next request; the end is not.
        self.emit(self.cut)?;
        self.emit(self.raw.len())?;
        self.publish()
    }

    /// Store the first `length` bytes as one block and keep the others for the next.
    fn emit(&mut self, length: usize) -> io::Result<()> {
        if length == 0 {
            return Ok(());
        }
        // Reuse the context, not the frame: each block must decode independently.
        let compressor = match &mut self.compressor {
            Some(compressor) => compressor,
            None => self.compressor.insert(zstd::bulk::Compressor::new(1)?),
        };
        let encoded = compressor.compress(&self.raw[..length])?;
        let hash = digest(&encoded);
        // Only batch the initial small blocks. Larger blocks stay streaming;
        // identical content addresses must not race within a batch.
        if self.pending.iter().any(|((key, ..), _)| *key == hash) {
            self.publish()?;
        }
        self.pending.push(((hash, encoded.len(), length), encoded));
        self.emitted += length;
        self.raw.drain(..length);
        (self.rolling, self.lowest, self.cut) = (0, u64::MAX, 0);
        self.scan(0);
        if self.pending.len() == durability::MAX_CONCURRENT_PAYLOAD_SYNCS
            || self.emitted >= SMALL_BLOCK_REGION
        {
            self.publish()?;
        }
        Ok(())
    }

    fn publish(&mut self) -> io::Result<()> {
        let path = self.path;
        durability::sync_payload_files(
            durability::SyncPhase::Publication,
            &self.pending,
            |((hash, stored, _), data)| {
                publish_object(path, hash, *stored as u64, SUFFIX, || stage_bytes(path, data))
            },
        )?;
        // Only expose the ordered manifest once every publication has succeeded.
        self.blocks.extend(self.pending.drain(..).map(|(block, _)| block));
        Ok(())
    }
}

impl Write for Sink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while !rest.is_empty() {
            let (held, limit) = (self.raw.len(), 2 * self.minimum());
            let (taken, later) = rest.split_at(rest.len().min(limit - held));
            self.raw.extend_from_slice(taken);
            self.scan(held);
            if self.raw.len() == limit {
                self.emit(self.cut)?;
            }
            rest = later;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn read(directory: &Path, blocks: &[Block], bytes: u64) -> io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(bytes as usize);
    let mut encoded = Vec::new();
    let mut context = zstd::zstd_safe::DCtx::try_create()
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    for (hash, stored, raw) in blocks {
        (|| {
            read_object(
                &directory.join(format!("{hash}.{SUFFIX}")),
                *stored as u64,
                &mut encoded,
            )?;
            if digest(&encoded) != *hash {
                return Err(io::Error::other(Cause::ChecksumMismatch));
            }
            let start = body.len();
            // Match Decoder::new's input boundaries: a whole contiguous frame
            // can select zstd's single-pass path instead of its window check.
            let reader = io::BufReader::with_capacity(zstd::zstd_safe::DCtx::in_size(), encoded.as_slice());
            let mut decoder = zstd::stream::read::Decoder::with_context(reader, &mut context);
            decoder.window_log_max(24)?;
            decoder.take(*raw as u64 + 1).read_to_end(&mut body)?;
            if body.len() - start != *raw {
                return Err(io::Error::other(Cause::LengthMismatch));
            }
            Ok(())
        })().map_err(|error| crate::history_gap::Failure::in_chunk(error, hash, *stored as u64))?;
    }
    Ok(body)
}

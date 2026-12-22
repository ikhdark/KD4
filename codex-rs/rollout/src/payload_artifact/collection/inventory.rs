//! Pass-local, exact candidate subtraction. No spill file survives its owner or
//! serves as evidence for a later pass. Only a complete inventory can be swept.
use super::super::replay_chunks;
use super::CapacityLimit;
use super::InventoryBudget;
use super::capacity_error;
use super::direct;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

// The old per-pass hash bound now applies to one resident partition. Split on
// a full byte of the content address, never on a truncated identity.
const MAX_PARTITION_KEYS: usize = 1_000_000;
const KEY_BYTES: usize = 33;
const BLOCK_BYTES: usize = KEY_BYTES * 2048;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) enum Key {
    Plain([u8; 32]),
    Chunk([u8; 32]),
}

impl Key {
    fn candidate(name: &str) -> Option<Self> {
        let (hash, suffix) = name.split_once('.')?;
        if hash.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
        let mut digest = [0; 32];
        hex::decode_to_slice(hash, &mut digest).ok()?;
        match suffix {
            "json" => Some(Self::Plain(digest)),
            replay_chunks::SUFFIX => Some(Self::Chunk(digest)),
            _ => None,
        }
    }

    fn partition(self) -> usize {
        match self {
            Self::Plain(hash) | Self::Chunk(hash) => usize::from(hash[0]),
        }
    }

    fn path(self, dir: &Path) -> PathBuf {
        let (hash, suffix) = match self {
            Self::Plain(hash) => (hash, "json"),
            Self::Chunk(hash) => (hash, replay_chunks::SUFFIX),
        };
        dir.join(format!("{}.{suffix}", hex::encode(hash)))
    }
}

// Buffer small partitions in memory. Full blocks spill to private delete-on-close
// handles; authenticate each block against memory before using it, even on sweep.
#[derive(Default)]
pub(super) struct Keys {
    tail: Vec<u8>,
    spill: Option<fs::File>,
    checksums: Vec<[u8; 32]>,
}

impl Keys {
    fn push(&mut self, key: Key) -> io::Result<()> {
        let (tag, digest) = match key {
            Key::Plain(hash) => (0, hash),
            Key::Chunk(hash) => (1, hash),
        };
        self.tail.push(tag);
        self.tail.extend_from_slice(&digest);
        if self.tail.len() == BLOCK_BYTES {
            let file = match &mut self.spill {
                Some(file) => file,
                None => self.spill.insert(tempfile::tempfile()?),
            };
            file.write_all(&self.tail)?;
            self.checksums.push(Sha256::digest(&self.tail).into());
            self.tail.clear();
        }
        Ok(())
    }

    fn visit(self, mut visit: impl FnMut(Key) -> io::Result<()>) -> io::Result<()> {
        let mut decode = |block: &[u8]| {
            for record in block.chunks_exact(KEY_BYTES) {
                let hash = record[1..].try_into().map_err(io::Error::other)?;
                visit(match record[0] {
                    0 => Key::Plain(hash),
                    1 => Key::Chunk(hash),
                    _ => return Err(io::Error::other("invalid inventory key")),
                })?;
            }
            Ok(())
        };
        if let Some(mut file) = self.spill {
            file.rewind()?;
            let mut block = vec![0; BLOCK_BYTES];
            for expected in self.checksums {
                file.read_exact(&mut block)?;
                if <[u8; 32]>::from(Sha256::digest(&block)) != expected {
                    return Err(io::Error::other("payload inventory checksum mismatch"));
                }
                decode(&block)?;
            }
        }
        decode(&self.tail)
    }

    pub(super) fn sweep(self, dir: &Path, budget: &InventoryBudget) -> io::Result<usize> {
        let mut removed = 0;
        self.visit(|key| {
            budget.yield_if_busy()?;
            fs::remove_file(key.path(dir))?;
            removed += 1;
            Ok(())
        })?;
        Ok(removed)
    }
}

#[derive(Default)]
struct Partition {
    candidates: usize,
    keys: Keys,
}

pub(super) struct Inventory(Box<[Partition]>);

impl Inventory {
    pub(super) fn scan(dir: &Path, budget: &mut InventoryBudget) -> io::Result<Self> {
        let mut buckets: Vec<_> = (0..=u8::MAX).map(|_| Partition::default()).collect();
        for entry in fs::read_dir(dir)? {
            budget.yield_if_busy()?;
            let entry = entry?;
            if let Some(key) = entry.file_name().to_str().and_then(Key::candidate)
                && entry.file_type()?.is_file()
            {
                let bucket = &mut buckets[key.partition()];
                if bucket.candidates == MAX_PARTITION_KEYS {
                    return Err(capacity_error(CapacityLimit::PartitionKeys, dir));
                }
                bucket.keys.push(key)?;
                bucket.candidates += 1;
            } else {
                // Unknown entries still consume the ordinary traversal budget.
                budget.visit_entry(dir)?;
            }
        }
        Ok(Self(buckets.into_boxed_slice()))
    }

    pub(super) fn retain(&mut self, key: Key) -> io::Result<()> {
        let bucket = &mut self.0[key.partition()];
        if bucket.candidates != 0 {
            bucket.keys.push(key)?;
        }
        Ok(())
    }

    pub(super) fn finish(self, dir: &Path, budget: &InventoryBudget) -> io::Result<Keys> {
        let mut garbage = Keys::default();
        for bucket in self.0.into_vec() {
            let mut pending = HashSet::new();
            pending
                .try_reserve(bucket.candidates)
                .map_err(io::Error::other)?;
            // The complete pool listing precedes every reference in each log.
            let mut candidates = bucket.candidates;
            bucket.keys.visit(|key| {
                budget.yield_if_busy()?;
                if candidates != 0 {
                    pending.insert(key);
                    candidates -= 1;
                } else {
                    pending.remove(&key);
                }
                Ok(())
            })?;
            for key in pending {
                budget.yield_if_busy()?;
                direct(&key.path(dir))?;
                garbage.push(key)?;
            }
        }
        Ok(garbage)
    }
}

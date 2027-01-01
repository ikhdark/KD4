//! Owns reading the part of a rollout that was added after an earlier pass.

use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

use codex_state::TurnHistoryFrontier;
use codex_state::TurnHistoryPass;
use codex_state::TurnHistorySource;
use sha2::Digest;
use sha2::Sha256;

use super::extraction::Extraction;
use super::extraction::Seen;
use crate::compression::existing_rollout_path_blocking;

/// Enough to tell a file that only grew from one that was written again.
const WITNESS_BYTES: usize = 4096;
const READ_BUFFER_BYTES: usize = 1 << 20;
/// Lines between two looks at the clock.
const LINES_PER_CHECK: u64 = 64;
/// Bytes between two looks at the clock while a compressed file is skipped.
const SKIP_BYTES: u64 = 16 * 1024 * 1024;

pub(super) enum Growth {
    Grown(TurnHistoryPass),
    /// Nothing was added.
    None,
    Missing,
    /// Time ran out. A part of the growth is no usable pass.
    Stopped,
}

/// The last bytes before a place in the rollout.
#[derive(Default)]
struct Witness(Vec<u8>);

impl Witness {
    fn add(&mut self, line: &[u8]) {
        let kept = &line[line.len().saturating_sub(WITNESS_BYTES)..];
        let surplus = (self.0.len() + kept.len()).saturating_sub(WITNESS_BYTES);
        self.0.drain(..surplus);
        self.0.extend_from_slice(kept);
    }

    fn sha256(&self) -> String {
        hex::encode(Sha256::digest(&self.0))
    }
}

/// Resumes at the frontier, or reads everything when the bytes before it are not the same any more.
pub(super) fn read(
    source: &TurnHistorySource, is_over: &dyn Fn() -> bool,
) -> io::Result<Growth> {
    let (thread, frontier) = (source.thread_id, source.frontier.clone());
    let Some(path) = existing_rollout_path_blocking(&source.rollout_path) else { return Ok(Growth::Missing) };
    let is_compressed = path.extension().is_some_and(|extension| extension == "zst");
    if let Some(frontier) = frontier {
        // Only a file that nobody writes gets compressed.
        let is_same = if is_compressed {
            !source.changed && frontier.seen_bytes > 0
        } else {
            std::fs::metadata(&path)?.len() == frontier.seen_bytes
        };
        if is_same {
            return Ok(Growth::None);
        }
        match open_at(&path, is_compressed, &frontier, is_over)? {
            Resumed::At(mut reader, witness) => {
                return read_turns(&mut reader, Extraction::new(&path, thread), Some(frontier), witness, is_over);
            }
            Resumed::OtherFile => {}
            Resumed::Stopped => return Ok(Growth::Stopped),
        }
    }
    read_turns(&mut open(&path, is_compressed)?, Extraction::new(&path, thread), None, Witness::default(), is_over)
}

fn open(path: &Path, is_compressed: bool) -> io::Result<Box<dyn BufRead>> {
    let file = File::open(path)?;
    Ok(if is_compressed {
        Box::new(BufReader::with_capacity(READ_BUFFER_BYTES, zstd::stream::read::Decoder::new(file)?))
    } else {
        Box::new(BufReader::with_capacity(READ_BUFFER_BYTES, file))
    })
}

enum Resumed {
    /// A reader at the frontier, and the bytes before it.
    At(Box<dyn BufRead>, Witness),
    /// Not the file of the last pass.
    OtherFile,
    Stopped,
}

fn open_at(
    path: &Path, is_compressed: bool, frontier: &TurnHistoryFrontier, is_over: &dyn Fn() -> bool,
) -> io::Result<Resumed> {
    let length = frontier.offset.min(WITNESS_BYTES as u64);
    let start = frontier.offset - length;
    let mut reader = if is_compressed {
        let mut reader = open(path, is_compressed)?;
        let mut left = start;
        while left > 0 {
            if is_over() {
                return Ok(Resumed::Stopped);
            }
            let skipped = io::copy(&mut (&mut reader).take(left.min(SKIP_BYTES)), &mut io::sink())?;
            if skipped == 0 {
                return Ok(Resumed::OtherFile);
            }
            left -= skipped;
        }
        reader
    } else {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(start))?;
        Box::new(BufReader::with_capacity(READ_BUFFER_BYTES, file)) as Box<dyn BufRead>
    };
    let mut witness = Witness::default();
    (&mut reader).take(length).read_to_end(&mut witness.0)?;
    Ok(if witness.sha256() == frontier.sha256 { Resumed::At(reader, witness) } else { Resumed::OtherFile })
}

fn read_turns(
    reader: &mut dyn BufRead, mut extraction: Extraction, resumed_from: Option<TurnHistoryFrontier>, mut witness: Witness,
    is_over: &dyn Fn() -> bool,
) -> io::Result<Growth> {
    let (mut offset, mut number) = resumed_from.as_ref().map_or((0, 0), |frontier| (frontier.offset, frontier.line));
    let mut resume = (offset, number, witness.sha256());
    let mut line = Vec::new();
    loop {
        if number % LINES_PER_CHECK == 0 && is_over() {
            return Ok(Growth::Stopped);
        }
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        // A record that is still being written belongs to the next pass.
        if line.last() != Some(&b'\n') {
            break;
        }
        let seen = extraction.observe(number, &line);
        // The last turn can still grow, so the next pass reads it again as a whole.
        if seen == Seen::NewTurn {
            resume = (offset, number, witness.sha256());
        }
        witness.add(&line);
        offset += line.len() as u64;
        number += 1;
        // A rollback must not remove turns a second time.
        if seen == Seen::Rollback {
            resume = (offset, number, witness.sha256());
        }
    }
    let (offset_to_resume, line_to_resume, sha256) = resume;
    let (turns, removed_before) = extraction.finish();
    Ok(Growth::Grown(TurnHistoryPass {
        resumed_from,
        frontier: TurnHistoryFrontier { offset: offset_to_resume, line: line_to_resume, sha256, seen_bytes: offset },
        turns,
        removed_before,
    }))
}

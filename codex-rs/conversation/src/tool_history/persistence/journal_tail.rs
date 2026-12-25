//! Owns truncating a journal to its last complete record.

use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;

use super::JournalStamp;

pub(super) fn repair_torn_tail(
    path: &std::path::PathBuf,
    current_stamp: Option<JournalStamp>,
    retained: bool,
    file: &mut std::fs::File,
) -> Result<u64, String> {
    let existing_len = current_stamp.as_ref().map_or(0, |stamp| stamp.len);
    if existing_len > 0 && !retained {
        // A complete journal needs only its final byte inspected. Scan an
        // incomplete tail backwards with fixed memory instead of rereading
        // the full journal into a growing allocation on every append.
        let mut chunk = [0_u8; 8 * 1024];
        let mut remaining = existing_len;
        let mut scan_bytes = 1;
        let complete_len = loop {
            if remaining == 0 {
                break 0;
            }
            let chunk_start = remaining.saturating_sub(scan_bytes);
            let chunk_len = (remaining - chunk_start) as usize;
            file.seek(SeekFrom::Start(chunk_start))
                .map_err(|error| format!("failed to seek tool-history journal: {error}"))?;
            file.read_exact(&mut chunk[..chunk_len])
                .map_err(|error| format!("failed to read tool-history journal: {error}"))?;
            if let Some(index) = chunk[..chunk_len].iter().rposition(|byte| *byte == b'\n') {
                break chunk_start + index as u64 + 1;
            }
            remaining = chunk_start;
            scan_bytes = chunk.len() as u64;
        };
        if complete_len < existing_len {
            // An append-only Windows handle cannot truncate. Keep append
            // semantics for records and use a writable handle for repair.
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|repair| repair.set_len(complete_len))
                .map_err(|error| {
                    format!("failed to repair incomplete tool-history journal: {error}")
                })?;
        }
    }
    Ok(existing_len)
}

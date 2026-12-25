//! Owns reuse of an existing artifact file as the backing of a new one.

use std::fs::File;
use std::io::Read;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use sha2::Digest;
use sha2::Sha256;

use crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
use crate::STREAMING_ARTIFACT_BUFFER_BYTES;
use crate::ToolOutputArtifactId;
use crate::canonical::staging::StageOwner;
use crate::canonical::staging::StagedLogicalSegment;
use crate::canonical::staging::staged_logical_segment_path;
use crate::open_regular_artifact;
use crate::snapshot::authentication::load_logical_metadata_with_snapshot;

pub(in crate::canonical) fn stage_shared_source_backing(owner: &StageOwner, backing: &str, canonical: &CanonicalToolResult) -> Option<(Vec<StagedLogicalSegment>, File)> {
    if !canonical.complete || canonical.bytes.len() > MAX_RAW_OUTPUT_ARTIFACT_BYTES { return None; }
    let id = backing.parse::<ToolOutputArtifactId>().ok()?;
    if id == owner.id { return None; }
    let source = owner.directory.join(format!("{id}.log"));
    let (metadata, bytes, lease) = load_logical_metadata_with_snapshot(&source, id).ok()?;
    if !metadata.coverage_complete()
        || metadata.canonical_bytes != canonical.exact_bytes
        || metadata.retained_bytes != canonical.exact_bytes
        || metadata.canonical_sha256 != canonical.sha256
        || metadata.segments.len() != 1 || metadata.segments[0].index != 0
        || metadata.segments[0].range != CanonicalByteRange::new(0, canonical.exact_bytes)
        || bytes.is_some()
    { return None; }
    let staged = staged_logical_segment_path(owner, 0);
    std::fs::hard_link(&source, &staged).ok()?;
    // Authenticate the installed link too: an external path replacement must
    // not substitute a different inode between validation and link creation.
    let valid = (|| {
        let (mut file, size) = open_regular_artifact(&staged).ok()?;
        if size != canonical.exact_bytes { return None; }
        // Compare/authenticate in a fixed slab, not two additional full blobs
        // outside the existing staging byte-admission budget.
        let mut buffer = [0u8; STREAMING_ARTIFACT_BUFFER_BYTES];
        let mut offset = 0usize;
        let mut digest = Sha256::new();
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 { break; }
            if canonical.bytes.get(offset..offset.checked_add(count)?)? != &buffer[..count] { return None; }
            digest.update(&buffer[..count]); offset += count;
        }
        (offset == canonical.bytes.len() && hex::encode(digest.finalize()) == canonical.sha256).then_some(())
    })().is_some();
    if !valid { let _ = std::fs::remove_file(&staged); return None; }
    Some((vec![StagedLogicalSegment { index:0,
        range:CanonicalByteRange::new(0, canonical.exact_bytes), path:staged, shared:true }], lease))
}

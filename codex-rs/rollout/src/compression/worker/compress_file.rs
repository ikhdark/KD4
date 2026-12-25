//! Owns the crash-safe replacement of one cold plain rollout by its compressed copy.

use std::fs::File;
use std::fs::FileTimes;
use std::fs::Permissions;
use std::io::Read;
use std::io::Write;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use super::super::TEMP_SUFFIX;
use super::super::path;
use super::super::try_lock_rollout_for_compression;

pub(super) const TEMP_PREFIX: &str = "rollout-compress-";

const COMPRESSION_LEVEL: i32 = 3;

const MIN_ROLLOUT_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::compression) enum CompressionOutcome {
    Compressed,
    SkippedNotCold,
    SkippedChanged,
    SkippedAlreadyCompressed,
    SkippedLocked,
}

impl CompressionOutcome {
    pub(in crate::compression) fn tag(self) -> &'static str {
        match self {
            CompressionOutcome::Compressed => "compressed",
            CompressionOutcome::SkippedNotCold => "skipped_not_cold",
            CompressionOutcome::SkippedChanged => "skipped_changed",
            CompressionOutcome::SkippedAlreadyCompressed => "skipped_already_compressed",
            CompressionOutcome::SkippedLocked => "skipped_locked",
        }
    }
}

pub(super) struct CompressionMeasurement {
    pub(super) outcome: CompressionOutcome,
    pub(super) source_bytes: Option<u64>,
    pub(super) compressed_bytes: Option<u64>,
}

impl CompressionMeasurement {
    pub(super) fn new(
        outcome: CompressionOutcome,
        source_bytes: Option<u64>,
        compressed_bytes: Option<u64>,
    ) -> Self {
        Self {
            outcome,
            source_bytes,
            compressed_bytes,
        }
    }
}

enum ColdFileState {
    Cold(FileState),
    NotCold(Option<FileState>),
}

pub(super) fn compress_rollout_if_cold_blocking(path: &Path) -> io::Result<CompressionMeasurement> {
    // A known-hot/missing/non-file candidate needs no physical lock. This
    // observation only skips work; eligible files are rechecked under the
    // lock below, and errors retain the original fenced diagnostic path.
    if let Ok(ColdFileState::NotCold(state)) = cold_file_state(path) {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedNotCold,
            state.map(|state| state.len),
            /*compressed_bytes*/ None,
        ));
    }
    // A home-authoritative sweep must not race a representation rename.
    let Some(_collector) = crate::payload_artifact::try_lock_compression(path)? else {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedLocked,
            /*source_bytes*/ None,
            /*compressed_bytes*/ None,
        ));
    };
    let Some(_rollout_lock) = try_lock_rollout_for_compression(path)? else {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedLocked,
            /*source_bytes*/ None,
            /*compressed_bytes*/ None,
        ));
    };
    let before = match cold_file_state(path)? {
        ColdFileState::Cold(state) => state,
        ColdFileState::NotCold(state) => {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedNotCold,
                state.map(|state| state.len),
                /*compressed_bytes*/ None,
            ));
        }
    };
    let source_bytes = Some(before.len);
    let compressed_path = path::compressed_rollout_path(path);
    if compressed_path.try_exists()?
        && !rollback_duplicate_compression(path, &compressed_path, &before)?
    {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedAlreadyCompressed,
            source_bytes,
            /*compressed_bytes*/ None,
        ));
    }

    let temp_dir = compressed_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(temp_dir)?;
    let mut temp_file = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .suffix(TEMP_SUFFIX)
        .tempfile_in(temp_dir)?;
    let mut source = super::super::open_regular_rollout_identity_file(path)?;
    super::super::require_rollout_identity(&source)?;
    let encoded_source_bytes = encode_zstd_to_writer(&mut source, temp_file.as_file_mut())?;
    temp_file.as_file_mut().flush()?;
    if encoded_source_bytes != before.len || !same_file_state(path, &before)? {
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedChanged,
            source_bytes,
            /*compressed_bytes*/ None,
        ));
    }
    verify_zstd(temp_file.as_file_mut(), &mut source, encoded_source_bytes)?;
    set_file_metadata(temp_file.as_file(), before.modified, &before.permissions)?;
    temp_file.as_file().sync_all()?;
    let compressed_bytes = temp_file.as_file().metadata()?.len();

    let published = match temp_file.persist_noclobber(compressed_path.as_path()) {
        Ok(file) => file,
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(CompressionMeasurement::new(
                CompressionOutcome::SkippedAlreadyCompressed,
                source_bytes,
                /*compressed_bytes*/ None,
            ));
        }
        Err(err) => return Err(err.error),
    };
    if !same_file_state(path, &before)?
        || !super::super::rollout_handles_same_identity(&source, &super::super::open_regular_rollout_identity_file(path)?)?
    {
        super::super::remove_owned_rollout_file(&compressed_path, &published)?;
        return Ok(CompressionMeasurement::new(
            CompressionOutcome::SkippedChanged,
            source_bytes,
            /*compressed_bytes*/ None,
        ));
    }
    if let Err(error) = super::super::remove_owned_rollout_file(path, &source) {
        // Only roll back a failed removal while this exact source remains.
        if same_file_state(path, &before)?
            && super::super::rollout_handles_same_identity(&source, &super::super::open_regular_rollout_identity_file(path)?)?
            && let Err(cleanup) = super::super::remove_owned_rollout_file(&compressed_path, &published)
        {
            return Err(io::Error::other(format!(
                "rollout source removal failed: {error}; compressed publication cleanup failed: {cleanup}"
            )));
        }
        return Err(error);
    }
    Ok(CompressionMeasurement::new(
        CompressionOutcome::Compressed,
        source_bytes,
        Some(compressed_bytes),
    ))
}

fn rollback_duplicate_compression(
    plain_path: &Path,
    compressed_path: &Path,
    expected: &FileState,
) -> io::Result<bool> {
    let compressed = super::super::open_rollout_duplicate(compressed_path)?;
    let metadata = compressed.metadata()?;
    // Our compressor copies these attributes. A different stamp is not
    // evidence of an interrupted publication; keep both representations.
    if metadata.modified()? != expected.modified || metadata.permissions() != expected.permissions
    {
        return Ok(false);
    }
    let plain = super::super::open_rollout_duplicate(plain_path)?;
    if !super::super::rollouts_have_identical_bytes(
        (plain_path, &plain),
        (compressed_path, &compressed),
    )? || !same_file_state(plain_path, expected)?
        || !super::super::rollout_handles_same_identity(
            &super::super::open_rollout_duplicate(plain_path)?,
            &plain,
        )?
    {
        return Ok(false);
    }
    let compared = compressed.metadata()?;
    if compared.len() != metadata.len()
        || compared.modified()? != metadata.modified()?
        || compared.permissions() != metadata.permissions()
    {
        return Ok(false);
    }
    // Keep the authoritative plain copy. Drop only the exact redundant
    // object we compared, then let the normal compression transaction retry.
    super::super::remove_owned_rollout_file(compressed_path, &compressed)?;
    Ok(true)
}

struct FileState {
    len: u64,
    modified: SystemTime,
    permissions: Permissions,
}

fn cold_file_state(path: &Path) -> io::Result<ColdFileState> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(ColdFileState::NotCold(None));
        }
        Err(err) => return Err(err),
    };
    if !metadata.is_file() {
        return Ok(ColdFileState::NotCold(None));
    }
    let modified = metadata.modified()?;
    let state = FileState {
        len: metadata.len(),
        modified,
        permissions: metadata.permissions(),
    };
    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    if age < MIN_ROLLOUT_AGE {
        return Ok(ColdFileState::NotCold(Some(state)));
    }
    Ok(ColdFileState::Cold(state))
}

fn same_file_state(path: &Path, expected: &FileState) -> io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() == expected.len
            && metadata.modified()? == expected.modified
            && metadata.permissions() == expected.permissions),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn encode_zstd_to_writer(input: &mut File, output: impl Write) -> io::Result<u64> {
    let mut encoder = zstd::stream::write::Encoder::new(output, COMPRESSION_LEVEL)?;
    let source_bytes = io::copy(input, &mut encoder)?;
    encoder.finish()?;
    Ok(source_bytes)
}

fn verify_zstd(input: &mut File, source: &mut File, expected_bytes: u64) -> io::Result<()> {
    use std::io::Seek;
    input.rewind()?;
    source.rewind()?;
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    // Compare the actual handles under the compression lock. A valid frame
    // with the expected length is not proof of identical content.
    let mut decoded = io::BufReader::new(decoder.by_ref().take(expected_bytes));
    let original = io::BufReader::new(source.take(expected_bytes));
    if !super::super::movement::readers_have_identical_bytes(original, &mut decoded)?
        || decoded.get_ref().limit() != 0
        // Check the frame tail and any following frames without draining excess output.
        || io::copy(&mut decoder.take(1), &mut io::sink())? != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "compressed rollout does not match its source",
        ));
    }
    Ok(())
}

fn set_file_metadata(
    file: &File,
    modified: SystemTime,
    permissions: &Permissions,
) -> io::Result<()> {
    file.set_times(FileTimes::new().set_modified(modified))?;
    file.set_permissions(permissions.clone())
}

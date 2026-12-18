//! Bounded directory listings for retention records and outstanding transactions.
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use crate::{
    ARTIFACT_RECLAIM_QUARANTINE, ArtifactProtection, LOGICAL_ARTIFACT_TRANSACTION_EXTENSION,
    metadata_is_reparse_point,
};
use crate::artifact_family::{
    artifact_is_protected_blocking, logical_artifact_disk_bytes, logical_artifact_stem,
};
use crate::canonical::staging::recover_abandoned_stages;
use crate::retention::index::{ArtifactRetentionRecord, RetentionIndex, normalized_retention_path};

#[derive(Debug)]
pub(crate) enum RetentionScanCandidate {
    Indexed(RetentionIndex),
    Oversized,
}

pub(crate) fn artifact_retention_record_blocking(
    path: &Path,
) -> std::io::Result<Option<ArtifactRetentionRecord>> {
    let bytes = logical_artifact_disk_bytes(path)?;
    artifact_retention_record_with_bytes_blocking(path, bytes)
}

pub(crate) fn artifact_retention_record_with_bytes_blocking(
    path: &Path,
    bytes: u64,
) -> std::io::Result<Option<ArtifactRetentionRecord>> {
    let link_metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if link_metadata.file_type().is_symlink() || metadata_is_reparse_point(&link_metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is a link or reparse point",
        ));
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !metadata.is_file() || metadata_is_reparse_point(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is not a regular file",
        ));
    }
    let protected = artifact_is_protected_blocking(path)?;
    let final_link_metadata = std::fs::symlink_metadata(path)?;
    if final_link_metadata.file_type().is_symlink()
        || metadata_is_reparse_point(&final_link_metadata)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path changed to a link or reparse point during retention observation",
        ));
    }
    let final_metadata = std::fs::metadata(path)?;
    if final_metadata.len() != metadata.len()
        || final_metadata.modified()? != metadata.modified()?
        || !final_metadata.is_file()
        || metadata_is_reparse_point(&final_metadata)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact metadata changed during retention observation",
        ));
    }
    let path = normalized_retention_path(path);
    Ok(Some(ArtifactRetentionRecord {
        path: path.clone(),
        thread_directory: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        bytes,
        modified: metadata.modified()?,
        protected,
    }))
}

/// Retention record from directory-listing metadata. Reconciliation discards
/// a scan that raced an internal mutation, so the scan needs no per-file reopen.
fn listed_retention_record(
    path: &Path,
    bytes: u64,
    metadata: &std::fs::Metadata,
    marker: Option<&(PathBuf, std::fs::Metadata)>,
) -> std::io::Result<ArtifactRetentionRecord> {
    if metadata.file_type().is_symlink() || metadata_is_reparse_point(metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is a link or reparse point",
        ));
    }
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "artifact path is not a regular file",
        ));
    }
    let protected = match marker {
        None => false,
        Some((marker_path, marker))
            if marker.is_file()
                && !metadata_is_reparse_point(marker)
                && ArtifactProtection::from_extension(
                    marker_path.extension().and_then(|extension| extension.to_str()),
                ).is_some_and(|protection| marker.len() == protection.marker_bytes().len() as u64) =>
        {
            true
        }
        Some((marker_path, _)) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid retention protection marker `{}`",
                    marker_path.display()
                ),
            ));
        }
    };
    // The scan root is normalized and listing names are exact, so the joined
    // path is already normalized; canonicalizing would reopen every artifact.
    let path = path.to_path_buf();
    Ok(ArtifactRetentionRecord {
        thread_directory: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        path,
        bytes,
        modified: metadata.modified()?,
        protected,
    })
}

/// One thread directory's retention records, read from its listing.
pub(crate) struct ThreadRetentionListing {
    pub(crate) records: Vec<ArtifactRetentionRecord>,
    /// Artifacts whose transaction markers were listed.
    pub(crate) transactions: Vec<PathBuf>,
    /// Evictable records when collected; otherwise every listed log.
    pub(crate) candidates: u64,
    /// More evictable records were listed than the record budget allowed.
    pub(crate) over_budget: bool,
}

/// Lists one thread directory. Listing metadata carries size, times, and link
/// attributes, so this opens no files; per-artifact opens took ~6 s at 14.5K
/// records. With a `record_budget`, every family's marker is validated but only
/// evictable (unprotected) records are returned and charged to that budget.
/// The transaction budget retains only the prefix the caller can use.
/// Listings can run without the shared lock, so an entry may
/// vanish mid-listing. Returns `None` when the directory no longer exists.
pub(crate) fn list_thread_retention_directory_blocking(
    directory: &Path,
    record_budget: Option<usize>,
    transaction_budget: usize,
) -> std::io::Result<Option<ThreadRetentionListing>> {
    let mut entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut listing = ThreadRetentionListing {
        records: Vec::new(),
        transactions: Vec::new(),
        candidates: 0,
        over_budget: false,
    };
    // Keep the no-per-file-open listing path for ordinary directories. If
    // protected history dwarfs the index capacity, finish discovery without
    // retaining families and stream a bounded record set in a second pass.
    let family_budget = record_budget.map(|budget| budget.saturating_mul(2).clamp(4096, 16384));
    let mut overflowed = false;
    let mut artifacts_by_stem =
        std::collections::HashMap::<String, (u64, Option<(PathBuf, std::fs::Metadata)>)>::new();
    let mut markers = std::collections::HashMap::<String, (PathBuf, std::fs::Metadata)>::new();
    let mut has_staging_entries = false;
    while let Some(entry) = entries.next().transpose()? {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        has_staging_entries |= name.starts_with('.');
        let extension = path.extension().and_then(|extension| extension.to_str());
        if extension == Some(LOGICAL_ARTIFACT_TRANSACTION_EXTENSION) {
            if listing.transactions.len() < transaction_budget {
                listing.transactions.push(path.with_extension("log"));
            }
            continue;
        }
        let is_log = extension == Some("log");
        if is_log {
            listing.candidates = listing.candidates.saturating_add(1);
        }
        if family_budget.is_none() || overflowed {
            continue;
        }
        let marker_stem = ArtifactProtection::from_extension(extension)
            .and_then(|protection| name.strip_suffix(protection.extension()))
            .and_then(|name| name.strip_suffix('.'));
        let Some(stem) = marker_stem.or_else(|| logical_artifact_stem(name)) else {
            continue;
        };
        let new_stem = if marker_stem.is_some() {
            !markers.contains_key(stem)
        } else {
            !artifacts_by_stem.contains_key(stem)
        };
        if new_stem
            && artifacts_by_stem.len().saturating_add(markers.len()) >= family_budget.unwrap_or(0)
        {
            overflowed = true;
            artifacts_by_stem.clear();
            markers.clear();
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if marker_stem.is_some() {
            markers.insert(stem.to_string(), (path, metadata));
            continue;
        }
        let bytes = metadata.len();
        let (entry_bytes, log_path) = if let Some(entry) = artifacts_by_stem.get_mut(stem) {
            entry
        } else {
            artifacts_by_stem.entry(stem.to_string()).or_default()
        };
        *entry_bytes = entry_bytes.checked_add(bytes).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "logical artifact byte total overflowed",
            )
        })?;
        if is_log {
            *log_path = Some((path, metadata));
        }
    }
    // Ordinary immutable families have no hidden staging files. Reuse this
    // listing to avoid two more full directory walks and a residency-lock
    // open for every inactive thread on a fresh process's first admission.
    // Staging cleanup touches only private pending files, not the committed
    // log/sidecar families collected above; its ownership locks stay intact.
    if has_staging_entries {
        recover_abandoned_stages(directory);
    }
    if let Some(record_budget) = record_budget {
        listing.candidates = 0;
        if overflowed {
            collect_bounded_thread_retention_records(directory, record_budget, &mut listing)?;
            return Ok(Some(listing));
        }
        for (stem, (bytes, log)) in artifacts_by_stem {
            let Some((path, metadata)) = log else {
                continue;
            };
            let record = listed_retention_record(&path, bytes, &metadata, markers.get(&stem))?;
            if record.protected {
                continue;
            }
            listing.candidates = listing.candidates.saturating_add(1);
            push_thread_retention_record(&mut listing, record_budget, record);
        }
    }
    Ok(Some(listing))
}

/// Second pass for unusually wide listings. Keep no state for protected
/// families, and sum sidecars and segments only for selected evictable logs.
fn collect_bounded_thread_retention_records(
    directory: &Path,
    record_budget: usize,
    listing: &mut ThreadRetentionListing,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "log")
            || path.file_name().and_then(|name| name.to_str()).is_none()
        {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut record = listed_retention_record(&path, 0, &metadata, None)?;
        for protection in [ArtifactProtection::ToolHistory, ArtifactProtection::DurableReceipt] {
            let marker = path.with_extension(protection.extension());
            match std::fs::symlink_metadata(&marker) {
                Ok(marker_metadata) => {
                    record = listed_retention_record(&path, 0, &metadata, Some(&(marker, marker_metadata)))?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if !record.protected {
            listing.candidates = listing.candidates.saturating_add(1);
            push_thread_retention_record(listing, record_budget, record);
        }
    }
    if listing.records.is_empty() {
        return Ok(());
    }
    let mut sizes = BTreeMap::new();
    for record in &listing.records {
        sizes.insert(record.path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default(), 0_u64);
    }
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(logical_artifact_stem) else { continue };
        let Some(bytes) = sizes.get_mut(stem) else { continue };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        *bytes = bytes.checked_add(metadata.len()).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "logical artifact byte total overflowed")
        })?;
    }
    let observed_sizes = listing.records.iter().map(|record| {
        record.path.file_stem().and_then(|stem| stem.to_str())
            .and_then(|stem| sizes.get(stem)).copied().unwrap_or(0)
    }).collect::<Vec<_>>();
    drop(sizes);
    for (record, bytes) in listing.records.iter_mut().zip(observed_sizes) {
        record.bytes = bytes;
    }
    Ok(())
}

fn push_thread_retention_record(
    listing: &mut ThreadRetentionListing,
    record_budget: usize,
    record: ArtifactRetentionRecord,
) {
    if listing.over_budget {
        return;
    }
    if listing.records.len() == record_budget {
        listing.over_budget = true;
        listing.records = Vec::new();
    } else {
        listing.records.push(record);
    }
}

/// The thread directories that a listing of `root` reaches, in directory order.
pub(crate) fn retention_thread_directories_blocking(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut directories = Vec::new();
    visit_retention_thread_directories_blocking(root, |path| directories.push(path))?;
    Ok(directories)
}

pub(crate) fn visit_retention_thread_directories_blocking(
    root: &Path,
    mut visit: impl FnMut(PathBuf),
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name() == ARTIFACT_RECLAIM_QUARANTINE {
            continue;
        }
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => visit(entry.path()),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Also returns the artifacts whose transaction markers were listed.
pub(crate) fn scan_retention_root_blocking(
    root: &Path,
    capacity: usize,
) -> std::io::Result<(RetentionScanCandidate, Vec<PathBuf>)> {

    let mut index = Some(RetentionIndex::default());
    let mut candidates_visited = 0_u64;
    let mut transactions = Vec::new();
    // Check the entire root listing before any per-directory staging recovery.
    for directory in retention_thread_directories_blocking(root)? {
        let record_budget = index
            .as_ref()
            .map(|_| capacity.saturating_sub(candidates_visited as usize));
        let transaction_budget = capacity.saturating_sub(transactions.len());
        let Some(listing) =
            list_thread_retention_directory_blocking(&directory, record_budget, transaction_budget)?
        else {
            continue;
        };
        candidates_visited = candidates_visited.saturating_add(listing.candidates);
        transactions.extend(listing.transactions);
        if listing.over_budget {
            index = None;
        }
        let Some(candidate_index) = index.as_mut() else {
            continue;
        };
        for record in listing.records {
            if !candidate_index.insert(record) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "retention index byte totals overflowed",
                ));
            }
        }
    }
    let candidate = match index {
        Some(mut index) => {
            index.near_limit_reconciled = index.is_near_limit();
            RetentionScanCandidate::Indexed(index)
        }
        None => RetentionScanCandidate::Oversized,
    };
    Ok((candidate, transactions))
}

//! Unmerged index entries are authoritative; worktree markers are only hints.
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

use crate::classification::literal_pathspec_batch;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git_command;
use crate::operations::read::read_git_command_with_input;
use crate::git_path::relative_git_paths;
use crate::operations::read::spawn_git_read;
use crate::revision::valid_oid;
use crate::inspection::MAX_INSPECTION_ENTRIES;
use crate::inspection::bounded_warnings;
use crate::inspection::repository_root;
use crate::operations::GitCommandControl;

const MARKER_SIZE_UNREADABLE: &str = "Cannot read conflict-marker-size attributes; see marker_size_error";

const CAPTURE_LIMIT: usize = 8 * 1024 * 1024;
const MARKER_BYTE_BUDGET: usize = 32 * 1024 * 1024;
const MARKER_RESULT_BUDGET: usize = MAX_INSPECTION_ENTRIES;

#[derive(PartialEq, Eq, Serialize)]
pub struct ConflictStage {
    /// 1 = base, 2 = ours, 3 = theirs. Missing stages remain absent.
    pub stage: u8,
    pub mode: String,
    pub oid: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictMarkerKind {
    Start,
    Base,
    Separator,
    End,
}

impl ConflictMarkerKind {
    pub const ALL: [Self; 4] = [
        Self::Start,
        Self::Base,
        Self::Separator,
        Self::End,
    ];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictMarkerScanStatus {
    Complete,
    Binary,
    Missing,
    NotRegularFile,
    Unreadable,
    ByteLimit,
    BudgetLimit,
}

impl ConflictMarkerScanStatus {
    pub const ALL: [Self; 7] = [
        Self::Complete,
        Self::Binary,
        Self::Missing,
        Self::NotRegularFile,
        Self::Unreadable,
        Self::ByteLimit,
        Self::BudgetLimit,
    ];
}

#[derive(Serialize)]
pub struct ConflictMarker {
    pub line: usize,
    pub kind: ConflictMarkerKind,
}

#[derive(Serialize)]
pub struct ConflictMarkerScan {
    pub status: ConflictMarkerScanStatus,
    pub marker_size: usize,
    pub bytes_scanned: usize,
    pub markers: Vec<ConflictMarker>,
    pub markers_truncated: bool,
    pub error: Option<String>,
    /// Detected markers omitted by either output limit; excludes unscanned bytes.
    #[serde(skip_serializing_if = "is_zero")]
    pub markers_omitted: usize,
}

impl ConflictMarkerScan {
    fn new(status: ConflictMarkerScanStatus, marker_size: usize) -> Self {
        Self {
            status,
            marker_size,
            bytes_scanned: 0,
            markers: Vec::new(),
            markers_truncated: false,
            error: None,
            markers_omitted: 0,
        }
    }
}

fn is_zero(value: &impl PartialEq<usize>) -> bool {
    *value == 0
}

#[derive(Serialize)]
pub struct GitConflict {
    pub path: String,
    pub stages: Vec<ConflictStage>,
    pub marker_scan: ConflictMarkerScan,
}

#[derive(Serialize)]
pub struct GitConflicts {
    pub repository_root: PathBuf,
    pub paths: Vec<String>,
    pub total_files: usize,
    pub files: Vec<GitConflict>,
    pub truncated: bool,
    pub coherent_snapshot_verified: bool,
    pub warnings: String,
    /// One diagnostic shared by all files whose marker size could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker_size_error: Option<String>,
}

/// Only read commands are issued; ls-files never refreshes or stages the index.
/// Dropping the future cancels the existing bounded Git process owner and scan.
pub async fn inspect_conflicts(
    cwd: PathBuf,
    paths: Vec<String>,
    max_files: usize,
    max_markers: usize,
) -> Result<GitConflicts, String> {
    if !(1..=MAX_INSPECTION_ENTRIES).contains(&max_files)
        || !(1..=MAX_INSPECTION_ENTRIES).contains(&max_markers)
        || paths.len() > 64
    {
        return Err(
            "Git conflicts requires max_files/max_markers 1..1000 and at most 64 paths".into(),
        );
    }
    let paths = relative_git_paths(&paths)?;
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let (mut entries, mut warnings) = read_unmerged(&root, &paths, control)?;
        let total_files = entries.len();
        entries.truncate(max_files);
        let sizes = marker_sizes(&root, &entries, control);
        if let Ok((_, stderr)) = &sizes {
            warnings.push_str(stderr);
            warnings = bounded_warnings(warnings.as_bytes());
        }
        let mut budget = MARKER_BYTE_BUDGET;
        let mut markers_remaining = MARKER_RESULT_BUDGET;
        for entry in &mut entries {
            control.check().map_err(|error| error.to_string())?;
            entry.marker_scan = match &sizes {
                Ok((sizes, _)) => scan_markers(
                    &root,
                    &entry.path,
                    sizes.get(&entry.path).copied().unwrap_or(7),
                    max_markers.min(markers_remaining),
                    &mut budget,
                    control,
                ),
                Err(_) => {
                    let mut scan = ConflictMarkerScan::new(ConflictMarkerScanStatus::Unreadable, 7);
                    scan.error = Some(
                        MARKER_SIZE_UNREADABLE.into(),
                    );
                    scan
                }
            };
            markers_remaining -= entry.marker_scan.markers.len();
        }
        control.check().map_err(|error| error.to_string())?;
        Ok(GitConflicts {
            repository_root: root,
            paths,
            total_files,
            files: entries,
            truncated: total_files > max_files,
            coherent_snapshot_verified: false,
            warnings,
            marker_size_error: sizes.err(),
        })
    })
    .await
}

fn read_unmerged(
    root: &Path,
    paths: &[String],
    control: &GitCommandControl,
) -> Result<(Vec<GitConflict>, String), String> {
    let mut remaining = paths;
    let mut entries = BTreeMap::<String, GitConflict>::new();
    let mut listing_bytes = 0;
    let mut stderr = Vec::new();
    loop {
        // An empty filter is one unrestricted ls-files query.
        let (batch, tail) = literal_pathspec_batch(remaining);
        let mut args = vec!["--literal-pathspecs", "ls-files", "--unmerged", "-z", "--"];
        args.extend(batch.iter().map(String::as_str));
        let output = read_git_command(root, &args, CAPTURE_LIMIT, control)?;
        if !output.status.success() {
            return Err(format!(
                "Git unmerged index read failed: {}",
                git_diagnostic(&output.stderr)
            ));
        }
        if stderr.len() + output.stderr.len() > CAPTURE_LIMIT {
            return Err("Git unmerged index warnings exceed the supported capture limit".into());
        }
        stderr.extend(output.stderr);
        for conflict in parse_unmerged(&output.stdout)? {
            match entries.entry(conflict.path.clone()) {
                Entry::Occupied(entry) if entry.get().stages != conflict.stages => {
                    return Err("Git unmerged index changed between path batches".into());
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(entry) => {
                    for stage in &conflict.stages {
                        // mode SP oid SP stage TAB path NUL
                        listing_bytes += stage.mode.len() + stage.oid.len() + 5 + conflict.path.len();
                    }
                    if listing_bytes > CAPTURE_LIMIT {
                        return Err("Git unmerged index exceeds the supported capture limit".into());
                    }
                    entry.insert(conflict);
                }
            }
        }
        if tail.is_empty() {
            break;
        }
        remaining = tail;
    }
    Ok((entries.into_values().collect(), bounded_warnings(&stderr)))
}

fn parse_unmerged(bytes: &[u8]) -> Result<Vec<GitConflict>, String> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "Git conflicts requires UTF-8 paths")?;
    let text = text
        .strip_suffix('\0')
        .ok_or("Unterminated unmerged index record")?;
    let mut files: BTreeMap<String, Vec<ConflictStage>> = BTreeMap::new();
    for record in text.split('\0') {
        let (header, path) = record
            .split_once('\t')
            .ok_or("Invalid unmerged index record")?;
        let fields = header.split(' ').collect::<Vec<_>>();
        if fields.len() != 3
            || fields[0].len() != 6
            || !fields[0].bytes().all(|byte| (b'0'..=b'7').contains(&byte))
            || !valid_oid(fields[1])
            || !matches!(fields[2], "1" | "2" | "3")
            || path.is_empty()
        {
            return Err("Invalid unmerged index fields".into());
        }
        let stage = fields[2].as_bytes()[0] - b'0';
        let stages = files.entry(path.to_string()).or_default();
        if stages.iter().any(|entry| entry.stage == stage) {
            return Err("Duplicate unmerged index stage".into());
        }
        stages.push(ConflictStage {
            stage,
            mode: fields[0].into(),
            oid: fields[1].into(),
        });
    }
    Ok(files
        .into_iter()
        .map(|(path, mut stages)| {
            stages.sort_by_key(|entry| entry.stage);
            GitConflict {
                path,
                stages,
                marker_scan: ConflictMarkerScan::new(ConflictMarkerScanStatus::Unreadable, 7),
            }
        })
        .collect())
}

fn marker_sizes(
    root: &Path,
    entries: &[GitConflict],
    control: &GitCommandControl,
) -> Result<(BTreeMap<String, usize>, String), String> {
    let mut sizes = BTreeMap::new();
    if entries.is_empty() {
        return Ok((sizes, String::new()));
    }
    let input = entries
        .iter()
        .flat_map(|entry| entry.path.bytes().chain([0]))
        .collect::<Vec<_>>();
    let output = read_git_command_with_input(
        root,
        &["check-attr", "-z", "--stdin", "conflict-marker-size"],
        None,
        &[],
        CAPTURE_LIMIT,
        control,
        Some(&input),
    )?;
    if !output.status.success() {
        return Err(format!(
            "Git check-attr failed ({}): {}",
            output.status,
            git_diagnostic(&output.stderr)
        ));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| "Non-UTF-8 Git attributes")?;
    let fields = text
        .strip_suffix('\0')
        .ok_or("Unterminated Git attributes")?
        .split('\0')
        .collect::<Vec<_>>();
    if fields.len() != entries.len() * 3 {
        return Err("Incomplete Git conflict-marker-size attributes".into());
    }
    for (fields, entry) in fields.as_chunks::<3>().0.iter().zip(entries) {
        if fields[0] != entry.path || fields[1] != "conflict-marker-size" {
            return Err("Mismatched Git conflict-marker-size attributes".into());
        }
        let size = fields[2]
            .parse::<i32>()
            .ok()
            .filter(|size| *size > 0)
            .map(|size| size as usize)
            .unwrap_or(7);
        sizes.insert(entry.path.clone(), size);
    }
    Ok((sizes, bounded_warnings(&output.stderr)))
}

fn scan_markers(
    root: &Path,
    path: &str,
    marker_size: usize,
    max_markers: usize,
    budget: &mut usize,
    control: &GitCommandControl,
) -> ConflictMarkerScan {
    let mut scan = ConflictMarkerScan::new(ConflictMarkerScanStatus::Complete, marker_size);
    // Do not intentionally follow symlinks/junctions or open special files.
    let mut absolute = root.to_path_buf();
    let components = Path::new(path).components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
        if !matches!(component, Component::Normal(_))
            || component.as_os_str().to_string_lossy().contains(':')
        {
            scan.status = ConflictMarkerScanStatus::NotRegularFile;
            return scan;
        }
        absolute.push(component);
        match std::fs::symlink_metadata(&absolute) {
            Ok(metadata)
                if !metadata.file_type().is_symlink()
                    && (if index + 1 == components.len() {
                        metadata.is_file()
                    } else {
                        metadata.is_dir()
                    }) => {}
            Ok(_) => {
                scan.status = ConflictMarkerScanStatus::NotRegularFile;
                return scan;
            }
            Err(error) => {
                scan.status = if error.kind() == std::io::ErrorKind::NotFound {
                    ConflictMarkerScanStatus::Missing
                } else {
                    ConflictMarkerScanStatus::Unreadable
                };
                scan.error = Some(error.to_string());
                return scan;
            }
        }
    }
    if *budget == 0 {
        scan.status = ConflictMarkerScanStatus::BudgetLimit;
        return scan;
    }
    let limit = (CAPTURE_LIMIT + 1).min(*budget);
    let mut bytes = Vec::new();
    let read = (|| -> std::io::Result<bool> {
        let mut file = codex_file_system::open_regular_file_no_follow(&absolute)?;
        let mut buffer = [0; 16 * 1024];
        while bytes.len() < limit {
            control.check()?;
            let count = file.read(&mut buffer[..(limit - bytes.len()).min(16 * 1024)])?;
            if count == 0 {
                return Ok(true);
            }
            bytes.extend_from_slice(&buffer[..count]);
        }
        Ok(false)
    })();
    *budget -= bytes.len();
    scan.bytes_scanned = bytes.len().min(CAPTURE_LIMIT);
    match read {
        Err(error) => {
            scan.status = ConflictMarkerScanStatus::Unreadable;
            scan.error = Some(error.to_string());
            return scan;
        }
        Ok(false) => {
            scan.status = if limit > CAPTURE_LIMIT {
                ConflictMarkerScanStatus::ByteLimit
            } else {
                ConflictMarkerScanStatus::BudgetLimit
            }
        }
        Ok(true) => {}
    }
    bytes.truncate(CAPTURE_LIMIT);
    if bytes.contains(&0) {
        scan.status = ConflictMarkerScanStatus::Binary;
        return scan;
    }
    let mut offset = 0;
    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        // An incomplete last line cannot certify a complete marker delimiter.
        offset += line.len() + 1;
        if scan.status != ConflictMarkerScanStatus::Complete && offset > bytes.len() {
            break;
        }
        let line = if index == 0 {
            line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line)
        } else {
            line
        };
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(first) = line.first() else {
            continue;
        };
        let kind = match first {
            b'<' => ConflictMarkerKind::Start,
            b'|' => ConflictMarkerKind::Base,
            b'=' => ConflictMarkerKind::Separator,
            b'>' => ConflictMarkerKind::End,
            _ => continue,
        };
        let width = line.iter().take_while(|byte| *byte == first).count();
        if width != marker_size
            || !(line.len() == width || (*first != b'=' && line.get(width) == Some(&b' ')))
        {
            continue;
        }
        if scan.markers.len() < max_markers {
            scan.markers.push(ConflictMarker {
                line: index + 1,
                kind,
            });
        } else {
            scan.markers_truncated = true;
            scan.markers_omitted += 1;
        }
    }
    scan
}

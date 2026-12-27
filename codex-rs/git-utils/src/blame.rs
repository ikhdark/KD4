use std::collections::HashMap;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

use crate::filter_config::disabled_filter_config;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::operations::read::read_git_command_with;
use crate::operations::read::read_git_lossy;
use crate::git_path::relative_git_path;
use crate::revision::resolve_read_revision;
use crate::operations::read::spawn_git_read;
use crate::operations::read::strip_git_line_ending;
use crate::revision::valid_oid;
use crate::inspection::repository_root;
use crate::historical::PATH_MISSING_AT_COMMIT;
use crate::operations::GitCommandControl;
use crate::revision::RAW_BOUNDARY_COMMIT_MISSING;
use crate::working_tree::INVALID_WORKING_TREE_PATH;

pub const MAX_BLAME_LINES: usize = 200;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_BLAME_BYTES: usize = 1024 * 1024;

pub(crate) const NOT_A_REGULAR_FILE: &str = "blame requires a regular file, not a tree, symlink or submodule";
const NOT_A_WORKING_TREE_FILE: &str = "working-tree blame requires a regular file inside the repository";
const SNAPSHOT_PATH_NOT_UTF8: &str = "snapshot path is not UTF-8";
const INVALID_INDEX_ENTRY: &str = "invalid Git index entry";
const MERGE_IN_PROGRESS: &str = "working-tree attribution is unavailable while a merge is in progress (MERGE_HEAD exists); committed attribution is a separate view";
const PATH_NOT_ATTRIBUTABLE: &str = "path is neither tracked at the baseline commit or in the index nor exactly an untracked file of this repository (check case, symlinked directories and submodules)";
const HISTORY_INCOMPLETE: &str = "history stops at a boundary with unavailable parents; boundary commit IDs are observations, not definitive origins";
pub(crate) const ATTRIBUTES_PREVENT_ATTRIBUTION: &str = "working-tree attribution is unavailable for files with filter, working-tree-encoding or ident attributes; committed attribution is a separate view";
const NORMALIZATION_CHANGED: &str = "working-tree blame normalization inputs changed during capture; take a fresh working-tree observation of the same selection";

#[derive(Clone, Copy, Debug, serde::Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlameSource {
    Revision,
    WorkingTree,
}

impl BlameSource {
    pub const ALL: [Self; 2] = [
        Self::Revision,
        Self::WorkingTree,
    ];
}

#[derive(Clone, Copy, Serialize)]
pub struct BlameRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlameAttribution {
    Committed,
    WorkingTree,
    UnavailableHistory,
}

impl BlameAttribution {
    pub const ALL: [Self; 3] = [
        Self::Committed,
        Self::WorkingTree,
        Self::UnavailableHistory,
    ];
}

#[derive(Serialize)]
pub struct BlameGroup {
    pub range: BlameRange,
    pub attribution: BlameAttribution,
    pub commit_oid: Option<String>,
    pub original_start: Option<usize>,
    pub original_path: Option<String>,
    pub boundary: bool,
}

#[derive(Serialize)]
pub struct BlameResult {
    pub repository_root: Option<PathBuf>,
    pub path: String,
    pub revision: String,
    pub source: BlameSource,
    pub commit_oid: Option<String>,
    /// Identity of the blamed content (working-tree bytes after Git's built-in
    /// EOL normalization); working-tree objects are not written.
    pub blob_oid: Option<String>,
    pub range: BlameRange,
    pub range_complete: bool,
    pub history_complete: bool,
    pub groups: Vec<BlameGroup>,
    pub unavailable_reason: Option<String>,
}

/// Attribution only: not a source-read receipt or proof of semantic authorship.
/// Shares the bounded process/Job owner and cancellation with historical reads.
pub async fn blame_range(
    cwd: PathBuf,
    path: String,
    revision: String,
    source: BlameSource,
    start: usize,
    end: usize,
) -> Result<BlameResult, String> {
    let path = relative_git_path(&path)?;
    if start == 0 || end < start || end - start >= MAX_BLAME_LINES {
        return Err(format!(
            "blame requires a one-based inclusive range of 1-{MAX_BLAME_LINES} lines"
        ));
    }
    spawn_git_read(move |control| {
        let mut result = BlameResult {
            repository_root: None,
            path,
            revision,
            source,
            commit_oid: None,
            blob_oid: None,
            range: BlameRange { start, end },
            range_complete: false,
            history_complete: false,
            groups: Vec::new(),
            unavailable_reason: None,
        };
        if let Err(error) = capture_blame(&cwd, &mut result, control) {
            result.groups.clear();
            result.unavailable_reason = Some(error);
        }
        Ok(result)
    })
    .await
}

fn capture_blame(
    cwd: &Path,
    result: &mut BlameResult,
    control: &GitCommandControl,
) -> Result<(), String> {
    let root = repository_root(cwd, control)?;
    result.repository_root = Some(root.clone());
    let commit = resolve_read_revision(&root, &result.revision, control)?;
    result.commit_oid = Some(commit.clone());
    let run = |args: &[&str], limit| read_git(&root, args, limit, control);
    let entry = run(
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            &commit,
            "--",
            &result.path,
        ],
        32 * 1024,
    )?;
    let blob = if entry.is_empty() {
        None
    } else {
        let (header, name) = entry
            .strip_suffix('\0')
            .and_then(|entry| entry.split_once('\t'))
            .ok_or("invalid Git tree entry")?;
        let fields = header.split(' ').collect::<Vec<_>>();
        if name != result.path
            || fields.len() != 3
            || !matches!(fields[0], "100644" | "100755")
            || fields[1] != "blob"
            || !valid_oid(fields[2])
        {
            return Err(NOT_A_REGULAR_FILE.into());
        }
        Some(fields[2].to_string())
    };
    let working = result.source == BlameSource::WorkingTree;
    let normalization = working
        .then(|| WorkingNormalization::capture(&root, &result.path, control))
        .transpose()?;
    // An uncommitted rename can be absent from the baseline but tracked by
    // the index. Use the same index observation we revalidate for EOL.
    let indexed = if let Some(normalization) = &normalization && blob.is_none() {
        normalization.is_indexed_regular(&result.path)?
    } else {
        false
    };
    let tracked = blob.is_some() || indexed;
    if working && tracked {
        // Git adds MERGE_HEAD as another parent of the working-tree commit,
        // crediting commits outside the single resolved baseline.
        let merge_head = run(&["rev-parse", "--git-path", "MERGE_HEAD"], 32 * 1024)?;
        if root
            .join(strip_git_line_ending(&merge_head))
            .try_exists()
            .map_err(|error| error.to_string())?
        {
            return Err(MERGE_IN_PROGRESS.into());
        }
    }
    // --contents is fed a captured private file, never a live path or a filter.
    // Even working-tree attribution uses the single resolved commit as baseline.
    let mut snapshot = None;
    let contents = if let Some(normalization) = &normalization {
        if !tracked {
            require_owned_untracked_path(&root, &result.path, control)?;
        }
        let bytes = read_working_file(&root, &result.path, MAX_FILE_BYTES)?
            .ok_or("working-tree blame exceeds the 8 MiB file limit")?;
        let mut temp = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        temp.write_all(&bytes).map_err(|error| error.to_string())?;
        let name = temp.path().to_str().ok_or(SNAPSHOT_PATH_NOT_UTF8)?;
        let has_cr = bytes.contains(&b'\r');
        let oid = working_blob_oid(
            &root,
            &result.path,
            name,
            has_cr,
            &normalization.filters,
            control,
        )?;
        normalization.revalidate(&root, &result.path, control)?;
        result.blob_oid = Some(oid);
        snapshot = Some(temp);
        String::from_utf8(bytes).map_err(|_| "working-tree blame requires UTF-8 text")?
    } else {
        let blob = blob
            .as_deref()
            .ok_or(PATH_MISSING_AT_COMMIT)?;
        let size = run(&["cat-file", "-s", blob], 1024)?
            .trim()
            .parse::<usize>()
            .map_err(|_| "invalid blob size")?;
        if size > MAX_FILE_BYTES {
            return Err("blame exceeds the 8 MiB file limit".into());
        }
        result.blob_oid = Some(blob.to_string());
        run(&["cat-file", "blob", blob], MAX_FILE_BYTES)?
    };
    if contents.contains('\0') {
        return Err("blame requires text without NUL bytes".into());
    }
    let lines = contents.bytes().filter(|byte| *byte == b'\n').count()
        + usize::from(!contents.is_empty() && !contents.ends_with('\n'));
    if result.range.end > lines {
        return Err(format!("requested range exceeds the {lines}-line source"));
    }
    if !tracked {
        result.groups.push(BlameGroup {
            range: BlameRange {
                start: result.range.start,
                end: result.range.end,
            },
            attribution: BlameAttribution::WorkingTree,
            commit_oid: None,
            original_start: None,
            original_path: None,
            boundary: false,
        });
    } else {
        let range = format!("{},{}", result.range.start, result.range.end);
        // Neutralize per-user settings that change attribution: ignore-revs
        // files credit other commits; blame.showRoot hides shallow boundaries.
        // Quoted paths keep filename records ASCII while other metadata (author,
        // summary) may be in a legacy encoding.
        let mut args = vec![
            "-c",
            "core.quotePath=true",
            "blame",
            "--incremental",
            "--no-textconv",
            "--no-progress",
            "--no-ignore-revs-file",
            "--no-root",
            "-L",
            &range,
        ];
        if let Some(snapshot) = &snapshot {
            args.extend([
                "--contents",
                snapshot
                    .path()
                    .to_str()
                    .ok_or(SNAPSHOT_PATH_NOT_UTF8)?,
            ]);
        }
        args.extend([&commit, "--", &result.path]);
        let output = if let Some(normalization) = &normalization {
            // --no-textconv alone does not stop clean/process filters on
            // --contents when a live attribute has changed since admission.
            let output = read_git_command_with(
                &root,
                &args,
                None,
                &normalization.filters,
                MAX_BLAME_BYTES,
                control,
            );
            if let Err(error) = normalization.revalidate(&root, &result.path, control) {
                result.blob_oid = None;
                return Err(error);
            }
            let output = output?;
            if !output.status.success() {
                return Err(format!("Git read failed: {}", git_diagnostic(&output.stderr)));
            }
            String::from_utf8_lossy(&output.stdout).into_owned()
        } else {
            read_git_lossy(&root, &args, MAX_BLAME_BYTES, control)?
        };
        result.groups = parse_blame(&output)?;
        result.groups.sort_by_key(|group| group.range.start);
        let mut next = result.range.start;
        let boundaries = crate::historical::read_raw_commit_parents(
            &root,
            result.groups.iter().filter(|group| group.boundary)
                .filter_map(|group| group.commit_oid.as_deref()),
            MAX_BLAME_BYTES,
            control,
        )?;
        for group in &mut result.groups {
            if group.range.start != next || group.range.end > result.range.end {
                return Err("Git blame returned incomplete or overlapping ranges".into());
            }
            next = group.range.end + 1;
            if group.boundary
                && let Some(oid) = &group.commit_oid
                && !boundaries.get(oid).ok_or(RAW_BOUNDARY_COMMIT_MISSING)?.is_empty()
            {
                group.attribution = BlameAttribution::UnavailableHistory;
            }
        }
        if next != result.range.end + 1 {
            return Err("Git blame did not cover the requested range".into());
        }
    }
    result.range_complete = true;
    result.history_complete = !result
        .groups
        .iter()
        .any(|group| matches!(group.attribution, BlameAttribution::UnavailableHistory));
    if !result.history_complete {
        result.unavailable_reason = Some(HISTORY_INCOMPLETE.into());
    }
    Ok(())
}

/// Bytes of a regular file inside the repository, or None when it is larger than `limit`.
pub(crate) fn read_working_file(
    root: &Path,
    path: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let live = root.join(path);
    let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
    let canonical_path = live.canonicalize().map_err(|error| error.to_string())?;
    if !canonical_path.starts_with(&canonical_root)
        || !std::fs::symlink_metadata(&live)
            .map_err(|error| error.to_string())?
            .is_file()
    {
        return Err(NOT_A_WORKING_TREE_FILE.into());
    }
    let file = codex_file_system::open_regular_file_no_follow(&canonical_root.join(path))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok((bytes.len() <= limit).then_some(bytes))
}

/// Untracked bytes have no history to follow. Require the exact on-disk name and this
/// repository as owner, so case aliases, symlinked directories, submodules and nested
/// repositories never pose as new uncommitted files.
pub(crate) fn require_owned_untracked_path(
    root: &Path,
    path: &str,
    control: &GitCommandControl,
) -> Result<(), String> {
    let live = root.join(path);
    let canonical_root = root.canonicalize().map_err(|error| error.to_string())?;
    let canonical_path = live.canonicalize().map_err(|error| error.to_string())?;
    let Ok(inside) = canonical_path.strip_prefix(&canonical_root) else {
        return Err(NOT_A_WORKING_TREE_FILE.into());
    };
    let exact = inside.iter().eq(path.split('/').map(std::ffi::OsStr::new));
    let parent = live.parent().ok_or(INVALID_WORKING_TREE_PATH)?;
    let owner = read_git(parent, &["rev-parse", "--show-toplevel"], 32 * 1024, control)?;
    let owner = PathBuf::from(strip_git_line_ending(&owner))
        .canonicalize()
        .map_err(|error| error.to_string())?;
    if !exact || owner != canonical_root {
        return Err(PATH_NOT_ATTRIBUTABLE.into());
    }
    Ok(())
}

/// Effective conversion inputs observed on both sides of the normalization
/// and blame commands. Working-tree attributes are preserved rather than
/// replaced with the historical commit's attributes.
#[derive(PartialEq)]
struct WorkingNormalization {
    attributes: String,
    index_entries: String,
    core_config: Vec<u8>,
    filters: Vec<(String, &'static str)>,
}

impl WorkingNormalization {
    fn capture(root: &Path, path: &str, control: &GitCommandControl) -> Result<Self, String> {
        let filters = disabled_filter_config(root, control)?;
        let attributes = read_git(
            root,
            &[
                "check-attr",
                "-z",
                "filter",
                "working-tree-encoding",
                "ident",
                "text",
                "crlf",
                "eol",
                "--",
                path,
            ],
            32 * 1024,
            control,
        )?;
        let fields = attributes.split_terminator('\0').collect::<Vec<_>>();
        if fields.len() != 18 {
            return Err("invalid working-tree blame attributes".into());
        }
        for triple in fields.as_chunks::<3>().0 {
            if matches!(triple[1], "filter" | "working-tree-encoding" | "ident")
                && !matches!(triple[2], "unspecified" | "unset")
            {
                return Err(ATTRIBUTES_PREVENT_ATTRIBUTION.into());
            }
        }

        // check-attr and blame can use indexed .gitattributes when the live
        // copy is unusable; hash-object --path does not load the index.
        let attribute_files = std::iter::once(".gitattributes".to_owned())
            .chain(
                path.match_indices('/')
                    .map(|(end, _)| format!("{}/.gitattributes", &path[..end])),
            )
            .collect::<Vec<_>>();
        let mut args = vec!["--literal-pathspecs", "ls-files", "-z", "--stage", "--", path];
        args.extend(attribute_files.iter().map(String::as_str));
        let index_entries = read_git(root, &args, MAX_BLAME_BYTES, control)?;
        for entry in index_entries.split_terminator('\0') {
            let (_, name) = entry.split_once('\t').ok_or(INVALID_INDEX_ENTRY)?;
            if !attribute_files.iter().any(|file| file == name) {
                continue;
            }
            // Git reads the working-tree copy only as a regular file below 100 MiB.
            let file = root.canonicalize().map_err(|error| error.to_string())?.join(name);
            let readable = codex_file_system::open_regular_file_no_follow(&file)
                .and_then(|file| file.metadata())
                .is_ok_and(|metadata| metadata.len() < 100 * 1024 * 1024);
            if !readable {
                return Err(attribute_file_unreadable(name));
            }
        }

        let config = read_git_command(
            root,
            &[
                "config",
                "--null",
                "--get-regexp",
                r"^core\.(autocrlf|eol|safecrlf)$",
            ],
            64 * 1024,
            control,
        )?;
        let core_config = if config.status.success() {
            config.stdout
        } else if config.status.code() == Some(1) {
            Vec::new()
        } else {
            return Err(format!(
                "Git blame normalization config read failed: {}",
                git_diagnostic(&config.stderr),
            ));
        };
        Ok(Self {
            attributes,
            index_entries,
            core_config,
            filters,
        })
    }

    fn is_indexed_regular(&self, path: &str) -> Result<bool, String> {
        let mut indexed = false;
        for entry in self.index_entries.split_terminator('\0') {
            let (header, name) = entry.split_once('\t').ok_or(INVALID_INDEX_ENTRY)?;
            if name == path {
                if !header.starts_with("100644 ") && !header.starts_with("100755 ") {
                    return Err(NOT_A_REGULAR_FILE.into());
                }
                indexed = true;
            }
        }
        Ok(indexed)
    }

    fn revalidate(&self, root: &Path, path: &str, control: &GitCommandControl) -> Result<(), String> {
        if Self::capture(root, path, control)? != *self {
            return Err(NORMALIZATION_CHANGED.into());
        }
        Ok(())
    }
}

/// Identity of the content Git blames for captured working-tree bytes: its
/// built-in EOL normalization, except that auto conversion (text=auto or
/// core.autocrlf) keeps bytes whose index copy already has CRLF ("safer
/// autocrlf"), which hash-object alone does not consult.
fn working_blob_oid(
    root: &Path,
    path: &str,
    snapshot: &str,
    has_cr: bool,
    filters: &[(String, &'static str)],
    control: &GitCommandControl,
) -> Result<String, String> {
    let hash = |conversion: &str, config: &[(String, &'static str)]| -> Result<String, String> {
        let output = read_git_command_with(
            root,
            &["hash-object", conversion, "--", snapshot],
            None,
            config,
            1024,
            control,
        )?;
        let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && valid_oid(&oid) {
            Ok(oid)
        } else {
            Err(format!(
                "invalid working-tree blob identity: {}",
                crate::historical::git_diagnostic(&output.stderr)
            ))
        }
    };
    let raw = hash("--no-filters", &[])?;
    // Filter/encoding/ident conversions were refused; EOL conversion only
    // removes CRs.
    if !has_cr {
        return Ok(raw);
    }
    // Configured drivers stay disabled even if attributes changed after
    // check-attr: --path conversion never runs a filter.
    let normalized = hash(format!("--path={path}").as_str(), filters)?;
    if raw == normalized {
        return Ok(raw);
    }
    let eol = read_git_lossy(
        root,
        &["--literal-pathspecs", "ls-files", "-z", "--eol", "--", path],
        MAX_BLAME_BYTES,
        control,
    )?;
    let unconverted = eol.split_terminator('\0').any(|entry| {
        entry.split_once('\t').is_some_and(|(info, name)| {
            let attribute = info
                .split_once("attr/")
                .map_or("", |(_, attribute)| attribute.trim_end());
            name == path
                && (info.starts_with("i/crlf ") || info.starts_with("i/mixed "))
                && (attribute.is_empty() || attribute.starts_with("text=auto"))
        })
    });
    Ok(if unconverted { raw } else { normalized })
}

fn parse_blame(output: &str) -> Result<Vec<BlameGroup>, String> {
    let mut lines = output.lines();
    let mut groups = Vec::new();
    let mut boundaries = HashMap::new();
    while let Some(header) = lines.next() {
        let fields = header.split(' ').collect::<Vec<_>>();
        if fields.len() != 4 || !valid_oid(fields[0]) {
            return Err("invalid Git blame header".into());
        }
        let number = |value: &str| {
            value
                .parse::<usize>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or("invalid Git blame line number")
        };
        let original = number(fields[1])?;
        let start = number(fields[2])?;
        let count = number(fields[3])?;
        let end = start
            .checked_add(count - 1)
            .ok_or("Git blame range overflow")?;
        let oid = fields[0];
        let working = oid.bytes().all(|byte| byte == b'0');
        let mut boundary = *boundaries.get(oid).unwrap_or(&false);
        let mut path = None;
        for line in lines.by_ref() {
            if line == "boundary" {
                boundary = true;
            }
            if let Some(name) = line.strip_prefix("filename ") {
                path = Some(
                    if let Some(quoted) = name
                        .strip_prefix('"')
                        .and_then(|name| name.strip_suffix('"'))
                    {
                        String::from_utf8(crate::unescape_c_bytes(quoted))
                            .map_err(|_| "Git blame path is not UTF-8")?
                    } else {
                        name.to_string()
                    },
                );
                break;
            }
        }
        let path = path.ok_or("Git blame omitted the original path")?;
        boundaries.insert(oid.to_string(), boundary);
        groups.push(BlameGroup {
            range: BlameRange { start, end },
            attribution: if working {
                BlameAttribution::WorkingTree
            } else {
                BlameAttribution::Committed
            },
            commit_oid: (!working).then(|| oid.to_string()),
            original_start: (!working).then_some(original),
            original_path: (!working).then_some(path),
            boundary,
        });
    }
    Ok(groups)
}

fn attribute_file_unreadable(name: &str) -> String {
    format!("working-tree attribution is unavailable while {name} is in the index but missing or unreadable in the working tree; committed attribution is a separate view")
}

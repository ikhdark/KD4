//! Source projections from the same bounded Git capture as its hunk coordinates.
use serde::Deserialize;
use serde::Serialize;

use crate::revision::valid_oid;
use crate::inspection::DiffFile;

const MISSING_INDEX_IDENTITIES: &str = "missing Git index identities";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffSourceRequest {
    #[serde(default = "default_context")]
    pub context_lines: usize,
    #[serde(default = "default_bytes")]
    pub max_bytes: usize,
    pub if_diff_sha256: Option<String>,
}

fn default_context() -> usize {
    3
}
fn default_bytes() -> usize {
    16 * 1024
}

impl DiffSourceRequest {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.context_lines > 100 || self.max_bytes > crate::inspection::MAX_PATCH_BYTES {
            return Err(
                "source ranges require context_lines 0..100 and max_bytes 0..131072".into(),
            );
        }
        if self.if_diff_sha256.as_deref().is_some_and(|hash| hash.len() != 64 || !valid_oid(hash)) {
            return Err("if_diff_sha256 must be a 64-hex complete diff identity".into());
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub struct DiffSourceRanges {
    pub coverage: &'static str,
    pub behavioral_review_complete: bool,
    pub coordinate_space: &'static str,
    pub context_lines: usize,
    pub files: Vec<SourceFile>,
    pub files_truncated: bool,
    pub returned_source_bytes: usize,
    pub ranges_complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceUnavailableReason {
    BinarySource,
    SourceNotUtf8,
    NotRegularFile,
}

#[derive(Serialize)]
pub struct SourceFile {
    pub old: SourceSide,
    pub new: SourceSide,
    pub hunks: Vec<SourceHunk>,
    pub total_hunks: usize,
    pub ranges_complete: bool,
    pub unavailable_reason: Option<SourceUnavailableReason>,
}

#[derive(Serialize)]
pub struct SourceSide {
    pub path: String,
    pub mode: String,
    pub blob_oid: Option<String>,
    pub present: bool,
}

#[derive(Serialize)]
pub struct SourceHunk {
    pub old: SourceRange,
    pub new: SourceRange,
}

#[derive(Serialize)]
pub struct SourceRange {
    /// When line_count is zero, start_line is Git's insertion/deletion anchor,
    /// not a source line. It may be zero at the start of an empty/absent side.
    pub start_line: usize,
    pub line_count: usize,
    pub text: String,
}

fn side(path: &str, mode: &str, oid: &str) -> SourceSide {
    SourceSide {
        path: path.into(),
        mode: mode.into(),
        present: mode != "000000",
        blob_oid: (!oid.bytes().all(|byte| byte == b'0')).then(|| oid.into()),
    }
}

pub(crate) fn resolve(
    files: &[DiffFile],
    patch: &[u8],
    request: &DiffSourceRequest,
    max_files: usize,
) -> Result<DiffSourceRanges, String> {
    let blocks = patch_file_blocks(files, patch)?;
    let mut remaining = request.max_bytes;
    let mut remaining_hunks = 1000usize;
    let mut selected = Vec::new();
    for (file, (first, second)) in files.iter().zip(blocks).take(max_files) {
        let mut source = SourceFile {
            old: side(&file.old_path, &file.old_mode, &file.old_oid),
            new: side(&file.new_path, &file.new_mode, &file.new_oid),
            hunks: Vec::new(),
            total_hunks: 0,
            ranges_complete: true,
            unavailable_reason: None,
        };
        let block = if let Some(added) = second {
            // Git renders a type change as a deletion followed by an addition,
            // with an all-zero synthetic side in each block. The raw record
            // still describes the actual old and new layers.
            bind_block_identities(first, Some(&mut source.old), None)?;
            bind_block_identities(added, None, Some(&mut source.new))?;
            if projectable_mode(&file.old_mode) {
                Some(first)
            } else if projectable_mode(&file.new_mode) {
                Some(added)
            } else {
                None
            }
        } else {
            bind_block_identities(first, Some(&mut source.old), Some(&mut source.new))?;
            (projectable_mode(&file.old_mode) && projectable_mode(&file.new_mode)).then_some(first)
        };
        source.unavailable_reason = if file.binary {
            Some(SourceUnavailableReason::BinarySource)
        } else if let Some(block) = block {
            match std::str::from_utf8(block) {
                Err(_) => Some(SourceUnavailableReason::SourceNotUtf8),
                Ok(text) => {
                    parse_hunks(text, &mut source, &mut remaining, &mut remaining_hunks)?;
                    for side in [&source.old, &source.new] {
                        if source.total_hunks != 0
                            && side.present
                            && projectable_mode(&side.mode)
                            && side.blob_oid.is_none()
                        {
                            return Err("Git did not identify a captured source side".into());
                        }
                    }
                    // Zero-length ranges in this block are on the unavailable
                    // non-regular side, even though that path itself is present.
                    second.is_some().then_some(SourceUnavailableReason::NotRegularFile)
                }
            }
        } else {
            Some(SourceUnavailableReason::NotRegularFile)
        };
        source.ranges_complete &= source.unavailable_reason.is_none();
        selected.push(source);
    }
    Ok(DiffSourceRanges {
        coverage: "changed_lines_with_context",
        behavioral_review_complete: false,
        coordinate_space: "git_blob_lines_after_builtin_normalization",
        context_lines: request.context_lines,
        files_truncated: files.len() > max_files,
        ranges_complete: files.len() <= max_files
            && selected.iter().all(|file| file.ranges_complete),
        files: selected,
        returned_source_bytes: request.max_bytes - remaining,
    })
}

fn projectable_mode(mode: &str) -> bool {
    matches!(mode, "000000" | "100644" | "100755")
}

pub(crate) type FileBlocks<'a> = (&'a [u8], Option<&'a [u8]>);

/// Match the ordered Git blocks to their raw file transitions without
/// regenerating or narrowing a diff. A raw T entry consumes its two blocks.
pub(crate) fn patch_file_blocks<'a>(
    files: &[DiffFile],
    patch: &'a [u8],
) -> Result<Vec<FileBlocks<'a>>, String> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in patch.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    if !patch.is_empty() && starts.first() != Some(&0) {
        return Err("missing Git patch block header".into());
    }
    starts.push(patch.len());
    let mut blocks = starts.windows(2).map(|pair| &patch[pair[0]..pair[1]]);
    let mode_matches = |block: &[u8], prefix: &[u8], mode: &str| {
        block
            .split(|byte| *byte == b'\n')
            .nth(1)
            .and_then(|line| line.strip_prefix(prefix))
            == Some(mode.as_bytes())
    };
    let mut grouped = Vec::new();
    for file in files {
        let first = blocks.next().ok_or("missing Git patch block for raw file")?;
        let second = if crate::inspection::DiffStatus::parse(&file.status) == crate::inspection::DiffStatus::TypeChange {
            let added = blocks.next().ok_or("missing Git type change addition block")?;
            if !mode_matches(first, b"deleted file mode ", &file.old_mode)
                || !mode_matches(added, b"new file mode ", &file.new_mode)
            {
                return Err("Git raw/patch type change mode mismatch".into());
            }
            Some(added)
        } else {
            None
        };
        grouped.push((first, second));
    }
    if blocks.next().is_some() {
        return Err("unexpected Git patch block without a raw file record".into());
    }
    Ok(grouped)
}

fn bind_block_identities(
    block: &[u8],
    old: Option<&mut SourceSide>,
    new: Option<&mut SourceSide>,
) -> Result<(), String> {
    // A working-tree raw OID can be zero. The full-index patch header
    // identifies Git's captured, normalized content without storing a blob.
    let Some(ids) = block
        .split(|byte| *byte == b'\n')
        .take_while(|line| !line.starts_with(b"@@ "))
        .find_map(|line| line.strip_prefix(b"index "))
    else {
        return Ok(());
    };
    let ids = std::str::from_utf8(ids).map_err(|_| "invalid Git index identities")?;
    let ids = ids.split(' ').next().ok_or(MISSING_INDEX_IDENTITIES)?;
    let (old_oid, new_oid) = ids.split_once("..").ok_or(MISSING_INDEX_IDENTITIES)?;
    for (side, oid) in [(old, old_oid), (new, new_oid)] {
        if !valid_oid(oid) {
            return Err("invalid Git patch source identity".into());
        }
        let zero = oid.bytes().all(|byte| byte == b'0');
        match side {
            Some(side) if side.blob_oid.as_ref().is_none_or(|raw| raw == oid) => {
                side.blob_oid = (!zero).then(|| oid.into());
            }
            None if zero => {}
            _ => return Err("Git raw/patch source identity mismatch".into()),
        }
    }
    Ok(())
}

fn coordinates(value: &str, prefix: char) -> Result<SourceRange, String> {
    let value = value.strip_prefix(prefix).ok_or("invalid Git hunk side")?;
    let (start, count) = value.split_once(',').unwrap_or((value, "1"));
    let start_line = start
        .parse::<usize>()
        .map_err(|_| "invalid Git hunk start")?;
    let line_count = count
        .parse::<usize>()
        .map_err(|_| "invalid Git hunk count")?;
    if (start_line == 0 && line_count != 0) || start_line.checked_add(line_count).is_none() {
        return Err("invalid Git hunk coordinates".into());
    }
    Ok(SourceRange {
        start_line,
        line_count,
        text: String::new(),
    })
}

fn parse_hunks(
    block: &str,
    source: &mut SourceFile,
    remaining: &mut usize,
    remaining_hunks: &mut usize,
) -> Result<(), String> {
    let mut lines = block.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let Some(header) = line.strip_prefix("@@ ") else {
            continue;
        };
        let mut header = header.trim_end_matches(['\r', '\n']).split(' ');
        let mut old = coordinates(header.next().ok_or("missing old hunk")?, '-')?;
        let mut new = coordinates(header.next().ok_or("missing new hunk")?, '+')?;
        if header.next() != Some("@@") {
            return Err("invalid Git hunk header".into());
        }
        let mut body = lines.clone();
        let mut sizes = (0, 0);
        visit_hunk(&mut lines, old.line_count, new.line_count, |before, after, text| {
            if before {
                sizes.0 += text.len();
            }
            if after {
                sizes.1 += text.len();
            }
        })?;
        source.total_hunks += 1;
        let bytes = sizes.0 + sizes.1;
        if bytes > *remaining || *remaining_hunks == 0 {
            source.ranges_complete = false;
            continue;
        }
        old.text = String::with_capacity(sizes.0);
        new.text = String::with_capacity(sizes.1);
        visit_hunk(&mut body, old.line_count, new.line_count, |before, after, text| {
            if before {
                old.text.push_str(text);
            }
            if after {
                new.text.push_str(text);
            }
        })?;
        *remaining -= bytes;
        *remaining_hunks -= 1;
        source.hunks.push(SourceHunk { old, new });
    }
    Ok(())
}

fn visit_hunk<'a>(
    lines: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
    old_lines: usize,
    new_lines: usize,
    mut visit: impl FnMut(bool, bool, &'a str),
) -> Result<(), String> {
    let (mut old_count, mut new_count) = (0, 0);
    while old_count < old_lines || new_count < new_lines {
        let line = lines.next().ok_or("truncated Git source hunk")?;
        // diff.suppressBlankEmpty may omit the space on empty context
        // lines. These still denote one LF on each source side.
        let (before, after, mut text) = match line.as_bytes().first() {
            Some(b' ') => (true, true, &line[1..]),
            Some(b'-') => (true, false, &line[1..]),
            Some(b'+') => (false, true, &line[1..]),
            _ if line == "\n" => (true, true, line),
            _ => return Err("invalid Git source hunk line".into()),
        };
        if lines.peek().is_some_and(|line| line.starts_with("\\ ")) {
            lines.next();
            text = text.strip_suffix('\n').unwrap_or(text);
        }
        old_count += usize::from(before);
        new_count += usize::from(after);
        if old_count > old_lines || new_count > new_lines {
            return Err("Git source hunk count mismatch".into());
        }
        visit(before, after, text);
    }
    Ok(())
}

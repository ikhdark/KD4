//! TypeScript filtering, declaration scanning, and generated-file post-processing.

mod declaration_scanner;
mod experimental_filter;
mod index_file;
mod wire_constraints;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
pub(super) use experimental_filter::filter_experimental_ts;
pub(super) use index_file::generate_index_ts;
pub(super) use wire_constraints::apply_wire_constraints;
use declaration_scanner::ScanState;
use declaration_scanner::type_declaration_start;

const GENERATED_TS_HEADER: &str = "// GENERATED CODE! DO NOT MODIFY BY HAND!\n\n";

// Support up to 64 MiB per TypeScript file without an unbounded allocation.
const MAX_TYPESCRIPT_HEADER_INPUT_BYTES: u64 = 64 * 1024 * 1024;

fn dir_not_read(dir: &Path) -> String {
    format!("Failed to read dir {}", dir.display())
}

fn trim_trailing_line_whitespace(content: &str) -> String {
    let mut trimmed = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        trimmed.push_str(body.trim_end_matches([' ', '\t']));
        trimmed.push_str(ending);
    }
    trimmed
}

pub(super) fn prepare_ts_with_header(path: &Path, normalize: bool) -> Result<()> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .with_context(|| format!("Failed to open {} for reading", path.display()))?
        .take(MAX_TYPESCRIPT_HEADER_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if bytes.len() as u64 > MAX_TYPESCRIPT_HEADER_INPUT_BYTES {
        return Err(anyhow!(
            "TypeScript file {} exceeds the {MAX_TYPESCRIPT_HEADER_INPUT_BYTES}-byte header processing limit",
            path.display()
        ));
    }
    let content = String::from_utf8(bytes)
        .with_context(|| format!("Failed to read {} as UTF-8", path.display()))?;

    if normalize {
        if content.starts_with(GENERATED_TS_HEADER) {
            return write_normalized_ts(path, &content);
        }
        let mut with_header = String::with_capacity(GENERATED_TS_HEADER.len() + content.len());
        with_header.push_str(GENERATED_TS_HEADER);
        with_header.push_str(&content);
        return fs::write(path, normalized_ts(&with_header))
            .with_context(|| format!("Failed to write {}", path.display()));
    }

    if content.starts_with(GENERATED_TS_HEADER) {
        return Ok(());
    }

    let mut f = fs::File::create(path)
        .with_context(|| format!("Failed to open {} for writing", path.display()))?;
    f.write_all(GENERATED_TS_HEADER.as_bytes())
        .with_context(|| format!("Failed to write header to {}", path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write content to {}", path.display()))?;
    Ok(())
}

pub(super) fn ts_files_in_recursive(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in
            fs::read_dir(&d).with_context(|| dir_not_read(&d))?
        {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            anyhow::ensure!(!kind.is_symlink(), "linked TypeScript output is not supported: {}", path.display());
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && path.extension() == Some(OsStr::new("ts")) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

// ts-rs can print member JSDoc on the same line as the preceding property
// separator. TypeScript then treats it as trivia instead of member docs.
fn attach_member_jsdoc(content: &str) -> Option<String> {
    if !content.contains("/**\n") {
        return None;
    }
    let (declaration, _) = type_declaration_start(content)?;
    let mut state = ScanState::default();
    let mut output = None;
    let mut start = 0;
    for (offset, ch) in content[declaration..].char_indices() {
        let index = declaration + offset;
        if ch == '/'
            && state.depth.brace > 0
            && !state.in_ignored_syntax()
            && content[index..].starts_with("/**\n")
        {
            let before = content[..index].trim_end_matches([' ', '\t']);
            if before.ends_with(['{', ',', ';']) {
                let output = output.get_or_insert_with(|| String::with_capacity(content.len()));
                output.push_str(&content[start..before.len()]);
                output.push('\n');
                start = index;
            }
        }
        state.observe(ch);
    }

    let mut output = output?;
    output.push_str(&content[start..]);
    Some(output)
}

pub(super) fn normalize_ts_files(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        write_normalized_ts(path, &content)?;
    }
    Ok(())
}

fn normalized_ts(content: &str) -> String {
    let documented = attach_member_jsdoc(content);
    trim_trailing_line_whitespace(documented.as_deref().unwrap_or(content))
}

fn write_normalized_ts(path: &Path, content: &str) -> Result<()> {
    let normalized = normalized_ts(content);
    if normalized != content {
        fs::write(path, normalized)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

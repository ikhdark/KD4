//! Reads the line-ending warning that Git for Windows prints for one path.

pub const WARNING_OPENING: &str = "warning: in the working copy of '";
const LF_TO_CRLF: &str = "', LF will be replaced by CRLF the next time Git touches it";
const CRLF_TO_LF: &str = "', CRLF will be replaced by LF the next time Git touches it";

/// Splits one warning, without its line break, into the path and the text after it.
pub fn split_warning(line: &str) -> Option<(&str, &str)> {
    let body = line.strip_prefix(WARNING_OPENING)?;
    let path = body.strip_suffix(LF_TO_CRLF).or_else(|| body.strip_suffix(CRLF_TO_LF))?;
    (!path.is_empty()).then(|| (path, &body[path.len()..]))
}

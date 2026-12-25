//! Owns cutting raw output bytes at UTF-8 scalar boundaries.

/// The length without an incomplete scalar at the end. Invalid bytes count as complete.
pub(crate) fn complete_utf8_prefix_len(bytes: &[u8]) -> usize {
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(_) => return bytes.len(),
            Err(error) => {
                offset += error.valid_up_to();
                let Some(error_len) = error.error_len() else {
                    return offset;
                };
                offset += error_len;
            }
        }
    }
    bytes.len()
}

pub(crate) fn split_valid_utf8_prefix_with_max<'a>(
    buffer: &mut &'a [u8],
    max_bytes: usize,
    flush_incomplete: bool,
) -> Option<&'a [u8]> {
    if buffer.is_empty() || max_bytes == 0 {
        return None;
    }

    let max_len = buffer.len().min(max_bytes);
    // Retain raw bytes, including invalid sequences. The only bytes to carry
    // to another event are an incomplete scalar at this chunk boundary.
    let split = if flush_incomplete && max_len == buffer.len() {
        max_len
    } else {
        complete_utf8_prefix_len(&buffer[..max_len])
    };
    if split == 0 {
        return None;
    }

    let (prefix, remaining) = buffer.split_at(split);
    *buffer = remaining;
    Some(prefix)
}

//! Owns cutting raw output bytes at UTF-8 scalar boundaries.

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
        let mut remainder = &buffer[..max_len];
        loop {
            match std::str::from_utf8(remainder) {
                Ok(_) => break max_len,
                Err(error) => match error.error_len() {
                    Some(invalid) => remainder = &remainder[error.valid_up_to() + invalid..],
                    None => break max_len - remainder.len() + error.valid_up_to(),
                },
            }
        }
    };
    if split == 0 {
        return None;
    }

    let (prefix, remaining) = buffer.split_at(split);
    *buffer = remaining;
    Some(prefix)
}

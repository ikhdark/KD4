/// Stateful normalizer for bytes written to a Windows pseudoconsole.
///
/// ConPTY accepts UTF-8 input, but an Enter key is represented by a carriage
/// return on Windows. This converts line feeds and collapses existing CRLF
/// sequences, including when the two bytes arrive in separate writes, so each
/// requested newline submits exactly one line. Backspace is encoded as DEL,
/// which ConPTY translates to `VK_BACK`. All other bytes, including UTF-8 and
/// terminal control characters, pass through unchanged.
#[derive(Default)]
pub struct WindowsTtyInputNormalizer {
    previous_was_cr: bool,
}

impl WindowsTtyInputNormalizer {
    pub fn normalize(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut normalized = bytes.to_vec();
        self.normalize_in_place(&mut normalized);
        normalized
    }

    /// Normalize the bytes already held in stdin custody without allocating a
    /// second buffer or releasing the charge for any compacted bytes early.
    pub fn normalize_payload(&mut self, payload: &mut crate::StdinPayload) {
        self.normalize_in_place(payload.bytes_for_normalization());
    }

    fn normalize_in_place(&mut self, bytes: &mut Vec<u8>) {
        let mut write = 0;
        for read in 0..bytes.len() {
            let byte = bytes[read];
            let normalized = match byte {
                b'\x08' => Some(b'\x7f'),
                b'\n' if self.previous_was_cr => None,
                b'\n' => Some(b'\r'),
                _ => Some(byte),
            };
            self.previous_was_cr = byte == b'\r';
            if let Some(normalized) = normalized {
                bytes[write] = normalized;
                write += 1;
            }
        }
        bytes.truncate(write);
    }
}


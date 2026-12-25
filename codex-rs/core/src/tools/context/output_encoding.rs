//! Owns decoding command bytes in an explicitly selected encoding.

use serde::Serialize;

#[derive(Debug, Clone, Copy, serde::Deserialize, Serialize)]
pub(crate) enum ExecOutputEncoding {
    #[serde(rename = "windows-1252")]
    Windows1252,
    #[serde(rename = "utf-16le")]
    Utf16Le,
}

impl ExecOutputEncoding {
    pub(crate) const ALL: [Self; 2] = [Self::Windows1252, Self::Utf16Le];

    pub(super) fn decode(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Windows1252 => {
                const C1: [char; 32] = [
                    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡',
                    'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
                    '\u{90}', '‘', '’', '“', '”', '•', '–', '—',
                    '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
                ];
                Some(
                    bytes
                        .iter()
                        .map(|&byte| match byte {
                            0x80..=0x9f => C1[usize::from(byte - 0x80)],
                            _ => char::from(byte),
                        })
                        .collect(),
                )
            }
            Self::Utf16Le => {
                if !bytes.len().is_multiple_of(2) {
                    return None;
                }
                char::decode_utf16(
                    bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes),
                )
                .collect::<Result<String, _>>()
                .ok()
            }
        }
    }
}

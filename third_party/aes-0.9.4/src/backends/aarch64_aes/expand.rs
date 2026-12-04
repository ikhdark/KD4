//! AES key expansion support.
use core::arch::aarch64::*;

pub(super) type RoundKeys<const RK: usize> = [uint8x16_t; RK];

mod words;

/// AES key expansion.
#[target_feature(enable = "aes")]
#[inline]
pub(super) fn expand_key<const N: usize, const RK: usize>(key: &[u8; N]) -> RoundKeys<RK> {
    words::expand_key_bytes(key, |word| sub_word(word)).map(|columns| {
        // SAFETY: each round contains exactly 16 input bytes. Load by byte lanes,
        // as we do for data blocks, regardless of native integer endianness.
        unsafe { vld1q_u8(columns.as_flattened().as_ptr()) }
    })
}

/// Compute inverse expanded keys (for decryption).
///
/// This is the reverse of the encryption keys, with the Inverse Mix Columns
/// operation applied to all but the first and last expanded key.
#[target_feature(enable = "aes")]
#[inline]
pub(super) fn inv_expanded_keys<const RK: usize>(keys: &[uint8x16_t; RK]) -> [uint8x16_t; RK] {
    const { assert!(matches!(RK, 11 | 13 | 15)) }

    core::array::from_fn(|i| {
        let k = keys[RK - 1 - i];
        if i == 0 || i == RK - 1 {
            k
        } else {
            vaesimcq_u8(k)
        }
    })
}

/// Sub bytes for a single AES word: used for key expansion.
#[target_feature(enable = "aes")]
#[inline]
fn sub_word(input: u32) -> u32 {
    #[cfg(target_endian = "little")]
    let input = vreinterpretq_u8_u32(vdupq_n_u32(input));
    #[cfg(target_endian = "big")]
    let input = {
        let columns = [input.to_le_bytes(); 4];
        // SAFETY: the buffer has 16 initialized bytes in AES column order.
        unsafe { vld1q_u8(columns.as_flattened().as_ptr()) }
    };

    // AES single round encryption (with a "round" key of all zeros)
    let sub_input = vaeseq_u8(input, vdupq_n_u8(0));

    #[cfg(target_endian = "little")]
    {
        vgetq_lane_u32(vreinterpretq_u32_u8(sub_input), 0)
    }
    #[cfg(target_endian = "big")]
    {
        let mut columns = [[0; 4]; 4];
        // SAFETY: the buffer can hold all 16 bytes.
        unsafe { vst1q_u8(columns.as_flattened_mut().as_mut_ptr(), sub_input) };
        u32::from_le_bytes(columns[0])
    }
}

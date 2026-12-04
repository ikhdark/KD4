//! Endian-independent serialization of the AArch64 round-key schedule.

/// AES round constants in the first byte of a little-endian word.
const ROUND_CONSTS: [u32; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
pub(super) fn expand_key_bytes<const N: usize, const RK: usize>(
    key: &[u8; N],
    sub_word: impl Fn(u32) -> u32,
) -> [[[u8; 4]; 4]; RK] {
    const { assert!(matches!((N, RK), (16, 11) | (24, 13) | (32, 15))) }

    let mut rounds = [[[0; 4]; 4]; RK];
    let columns = rounds.as_flattened_mut();
    let (key_columns, _) = key.as_chunks::<4>();
    let nk = N / 4;
    columns[..nk].copy_from_slice(key_columns);

    // FIPS 197, KEYEXPANSION(): each stored column is in AES byte order.
    // The recurrence uses little-endian numbers for RotWord and Rcon.
    for i in nk..columns.len() {
        let mut word = u32::from_le_bytes(columns[i - 1]);
        if i % nk == 0 {
            word = sub_word(word).rotate_right(8) ^ ROUND_CONSTS[i / nk - 1];
        } else if nk > 6 && i % nk == 4 {
            word = sub_word(word);
        }
        columns[i] = (u32::from_le_bytes(columns[i - nk]) ^ word).to_le_bytes();
    }
    rounds
}

#[cfg(test)]
mod tests {
    use super::*;
    use hex_literal::hex;

    fn gf_mul(mut a: u8, mut b: u8) -> u8 {
        let mut result = 0;
        while b != 0 {
            if b & 1 != 0 {
                result ^= a;
            }
            a = (a << 1) ^ if a & 0x80 == 0 { 0 } else { 0x1b };
            b >>= 1;
        }
        result
    }

    // Use the field inverse and affine transform from FIPS 197 as an
    // independent test SubWord, without using any platform intrinsics.
    fn sub_word(word: u32) -> u32 {
        u32::from_le_bytes(word.to_le_bytes().map(|byte| {
            let inverse = (0..254).fold(1, |acc, _| gf_mul(acc, byte));
            inverse
                ^ inverse.rotate_left(1)
                ^ inverse.rotate_left(2)
                ^ inverse.rotate_left(3)
                ^ inverse.rotate_left(4)
                ^ 0x63
        }))
    }

    fn check<const N: usize, const RK: usize>(
        key: &[u8; N],
        first_generated: &[u8; 4],
        last_round: &[u8; 16],
    ) {
        let rounds = expand_key_bytes::<N, RK>(key, sub_word);
        let bytes = rounds.as_flattened().as_flattened();
        assert_eq!(&bytes[..N], key);
        assert_eq!(&bytes[N..N + 4], first_generated);
        assert_eq!(rounds[RK - 1].as_flattened(), last_round);
    }

    #[test]
    fn fips_197_appendix_a_round_key_bytes() {
        check::<16, 11>(
            &hex!("2b7e151628aed2a6abf7158809cf4f3c"),
            &hex!("a0fafe17"),
            &hex!("d014f9a8c9ee2589e13f0cc8b6630ca6"),
        );
        check::<24, 13>(
            &hex!("8e73b0f7da0e6452c810f32b809079e562f8ead2522c6b7b"),
            &hex!("fe0c91f7"),
            &hex!("e98ba06f448c773c8ecc720401002202"),
        );
        check::<32, 15>(
            &hex!("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4"),
            &hex!("9ba35411"),
            &hex!("fe4890d1e6188d0b046df344706c631e"),
        );
    }
}

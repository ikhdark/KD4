use super::*;
use hex_literal::hex;

const LENGTHS: &[usize] = &[
    0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 23, 24, 25, 28, 29, 30, 31, 32, 47, 48, 49, 59, 60, 61,
    62, 63, 64, 65, 95, 100, 127, 128, 129, 256,
];
const MAX_BLOCKS: usize = 256;

fn check_batches(
    enc: &impl BlockCipherEncrypt<BlockSize = U16>,
    dec: &impl BlockCipherDecrypt<BlockSize = U16>,
    fips_ciphertext: Block,
) {
    let plaintext = core::array::from_fn::<_, MAX_BLOCKS, _>(|i| {
        Block::from(core::array::from_fn::<_, 16, _>(|j| {
            (i * (2 * j + 1) + 17 * j) as u8
        }))
    });

    // Establish the scalar oracle with an external known answer, then compare
    // the batch path against it for distinct inputs in different vector lanes.
    let mut ciphertext = plaintext;
    for block in &mut ciphertext {
        enc.encrypt_block(block);
    }
    assert_eq!(ciphertext[0], fips_ciphertext);
    let mut fips_plaintext = fips_ciphertext;
    dec.decrypt_block(&mut fips_plaintext);
    assert_eq!(fips_plaintext, plaintext[0]);

    for &len in LENGTHS {
        let mut output = plaintext;
        enc.encrypt_blocks(&mut output[..len]);
        assert_eq!(output[..len], ciphertext[..len], "encrypt in place: {len}");
        assert_eq!(
            output[len..],
            plaintext[len..],
            "encrypt tail sentinel: {len}"
        );

        let mut output = [Block::default(); MAX_BLOCKS];
        enc.encrypt_blocks_b2b(&plaintext[..len], &mut output[..len])
            .unwrap();
        assert_eq!(output[..len], ciphertext[..len], "encrypt b2b: {len}");
        assert!(output[len..].iter().all(|block| *block == Block::default()));

        let mut output = ciphertext;
        dec.decrypt_blocks(&mut output[..len]);
        assert_eq!(output[..len], plaintext[..len], "decrypt in place: {len}");
        assert_eq!(
            output[len..],
            ciphertext[len..],
            "decrypt tail sentinel: {len}"
        );

        let mut output = [Block::default(); MAX_BLOCKS];
        dec.decrypt_blocks_b2b(&ciphertext[..len], &mut output[..len])
            .unwrap();
        assert_eq!(output[..len], plaintext[..len], "decrypt b2b: {len}");
        assert!(output[len..].iter().all(|block| *block == Block::default()));
    }
}

macro_rules! batch_test {
    ($test:ident, $aes:ident, $enc:ident, $dec:ident, $size:literal, $ct:literal) => {
        #[test]
        fn $test() {
            let key = Array::from(core::array::from_fn::<_, $size, _>(|i| i as u8));
            let enc = $enc::new(&key);
            let dec = $dec::new(&key);
            let expected = Block::from(hex!($ct));

            // Test the unmodified public dispatch first on every architecture.
            check_batches(&enc, &dec, expected);
            check_batches(&$aes::from(&enc), &$dec::from(&enc), expected);
            check_batches(&$aes::new(&key), &$dec::from(enc.clone()), expected);

            // Also exercise hardware backends that the host can execute but
            // which are not its preferred backend. The available choices use
            // exactly the same narrow key representation as the selected one.
            #[cfg(all(
                any(target_arch = "x86_64", target_arch = "x86"),
                not(aes_backend = "soft")
            ))]
            {
                let mut enc = enc;
                let mut dec = dec;
                let selected = x86_backend::selected();
                for backend in [Token::Aes, Token::Vaes256] {
                    if backend >= selected {
                        break;
                    }
                    enc.token = backend;
                    dec.token = backend;
                    check_batches(&enc, &dec, expected);
                    check_batches(&$aes::from(&enc), &$dec::from(&enc), expected);
                }
            }
        }
    };
}

// AES known-answer examples from FIPS 197 (2001), Appendix C.
batch_test!(
    aes128_batch_boundaries,
    Aes128,
    Aes128Enc,
    Aes128Dec,
    16,
    "69c4e0d86a7b0430d8cdb78070b4c55a"
);
batch_test!(
    aes192_batch_boundaries,
    Aes192,
    Aes192Enc,
    Aes192Dec,
    24,
    "dda97ca4864cdfe06eaf70a0ec0d7191"
);
batch_test!(
    aes256_batch_boundaries,
    Aes256,
    Aes256Enc,
    Aes256Dec,
    32,
    "8ea2b7ca516745bfeafc49904b496089"
);

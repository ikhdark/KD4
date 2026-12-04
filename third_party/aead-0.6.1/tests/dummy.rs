//! This module defines dummy (horribly insecure!) AEAD implementations
//! to test implementation of the AEAD traits and helper macros in the `dev` module.

#![cfg(any(
    feature = "dev",
    feature = "arrayvec",
    feature = "bytes",
    feature = "alloc"
))]
#![allow(missing_docs, reason = "tests")]
#![allow(clippy::trivially_copy_pass_by_ref, reason = "tests")]
#![allow(clippy::unwrap_used, reason = "tests")]

use aead::{
    AeadCore, AeadInOut, Error, Key, KeyInit, KeySizeUser, Nonce, Result, Tag, TagPosition,
    array::Array, consts::U8,
};
use core::fmt;
use inout::InOutBuf;

struct DummyAead {
    key: [u8; 8],
}

impl fmt::Debug for DummyAead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DummyAead").finish_non_exhaustive()
    }
}

impl DummyAead {
    fn process_aad(&self, nonce: &[u8; 8], aad: &[u8]) -> u64 {
        let mut tag = u64::from_le_bytes(*nonce);
        let key = u64::from_le_bytes(self.key);

        let mut aad_iter = aad.chunks_exact(8);
        for chunk in &mut aad_iter {
            tag ^= u64::from_le_bytes(chunk.try_into().unwrap());
            tag = tag.wrapping_add(key);
        }
        let aad_rem = aad_iter.remainder();
        if !aad_rem.is_empty() {
            let mut chunk = [0u8; 8];
            chunk[..aad_rem.len()].copy_from_slice(aad_rem);
            tag ^= u64::from_le_bytes(chunk);
            tag = tag.wrapping_add(key);
        }

        tag
    }

    fn encrypt_inner(
        &self,
        nonce: &[u8; 8],
        aad: &[u8],
        buffer: InOutBuf<'_, '_, u8>,
    ) -> Result<[u8; 8]> {
        let mut tag = self.process_aad(nonce, aad);

        let (blocks, mut rem) = buffer.into_chunks::<U8>();
        for mut block in blocks {
            block.xor_in2out(&self.key.into());
            tag ^= u64::from_be_bytes(block.get_out().0);
        }

        if !rem.is_empty() {
            rem.xor_in2out(&self.key[..rem.len()]);

            let out_rem = rem.get_out();
            let mut block = [0u8; 8];
            block[..out_rem.len()].copy_from_slice(out_rem);
            tag ^= u64::from_le_bytes(block);
        }

        Ok(tag.to_le_bytes())
    }

    fn decrypt_inner(
        &self,
        nonce: &[u8; 8],
        aad: &[u8],
        mut buffer: InOutBuf<'_, '_, u8>,
        tag: &[u8; 8],
    ) -> Result<()> {
        let exp_tag = u64::from_le_bytes(*tag);
        let mut tag = self.process_aad(nonce, aad);

        let (blocks, mut rem) = buffer.reborrow().into_chunks::<U8>();
        for mut block in blocks {
            tag ^= u64::from_be_bytes(block.get_in().0);
            block.xor_in2out(&self.key.into());
        }

        if !rem.is_empty() {
            let in_rem = rem.get_in();
            let mut block = [0u8; 8];
            block[..in_rem.len()].copy_from_slice(in_rem);
            tag ^= u64::from_le_bytes(block);

            rem.xor_in2out(&self.key[..rem.len()]);
        }

        if tag == exp_tag {
            Ok(())
        } else {
            buffer.get_out().fill(0);
            Err(Error)
        }
    }
}

#[derive(Debug)]
pub struct PrefixDummyAead(DummyAead);

impl KeySizeUser for PrefixDummyAead {
    type KeySize = U8;
}

impl KeyInit for PrefixDummyAead {
    fn new(key: &Key<Self>) -> Self {
        Self(DummyAead { key: key.0 })
    }
}

impl AeadCore for PrefixDummyAead {
    type NonceSize = U8;
    type TagSize = U8;
    const TAG_POSITION: TagPosition = TagPosition::Prefix;
}

impl AeadInOut for PrefixDummyAead {
    fn encrypt_inout_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        buffer: InOutBuf<'_, '_, u8>,
    ) -> Result<Tag<Self>> {
        self.0.encrypt_inner(nonce.into(), aad, buffer).map(Array)
    }

    fn decrypt_inout_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        buffer: InOutBuf<'_, '_, u8>,
        tag: &Tag<Self>,
    ) -> Result<()> {
        self.0.decrypt_inner(nonce.into(), aad, buffer, tag.into())
    }
}

#[derive(Debug)]
pub struct PostfixDummyAead(DummyAead);

impl KeySizeUser for PostfixDummyAead {
    type KeySize = U8;
}

impl KeyInit for PostfixDummyAead {
    fn new(key: &Key<Self>) -> Self {
        Self(DummyAead { key: key.0 })
    }
}

impl AeadCore for PostfixDummyAead {
    type NonceSize = U8;
    type TagSize = U8;
    const TAG_POSITION: TagPosition = TagPosition::Postfix;
}

impl AeadInOut for PostfixDummyAead {
    fn encrypt_inout_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        buffer: InOutBuf<'_, '_, u8>,
    ) -> Result<Tag<Self>> {
        self.0.encrypt_inner(nonce.into(), aad, buffer).map(Array)
    }

    fn decrypt_inout_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        buffer: InOutBuf<'_, '_, u8>,
        tag: &Tag<Self>,
    ) -> Result<()> {
        self.0.decrypt_inner(nonce.into(), aad, buffer, tag.into())
    }
}

#[cfg(feature = "dev")]
mod tests {
    use super::{AeadCore, AeadInOut, Error, InOutBuf, Nonce, Result, Tag, TagPosition, U8};
    use super::{PostfixDummyAead, PrefixDummyAead};

    aead::new_pass_test!(dummy_prefix_pass, "prefix_pass", PrefixDummyAead);
    aead::new_fail_test!(dummy_prefix_fail, "prefix_fail", PrefixDummyAead);
    aead::new_pass_test!(dummy_postfix_pass, "postfix_pass", PostfixDummyAead);
    aead::new_fail_test!(dummy_postfix_fail, "postfix_fail", PostfixDummyAead);

    const OMIT_ENCRYPT_OUTPUT: u8 = 0;
    const OMIT_DECRYPT_OUTPUT: u8 = 1;
    const ACCEPT_BAD_TAG_SEPARATE: u8 = 2;
    const ACCEPT_BAD_TAG_ALIASED: u8 = 3;

    // Test double only: modes omit one required behavior of the detached trait.
    struct DetachedProbe<const PREFIX: bool, const MODE: u8>;

    impl<const PREFIX: bool, const MODE: u8> super::KeySizeUser for DetachedProbe<PREFIX, MODE> {
        type KeySize = U8;
    }

    impl<const PREFIX: bool, const MODE: u8> super::KeyInit for DetachedProbe<PREFIX, MODE> {
        fn new(_: &super::Key<Self>) -> Self {
            Self
        }
    }

    impl<const PREFIX: bool, const MODE: u8> AeadCore for DetachedProbe<PREFIX, MODE> {
        type NonceSize = U8;
        type TagSize = U8;
        const TAG_POSITION: TagPosition = if PREFIX {
            TagPosition::Prefix
        } else {
            TagPosition::Postfix
        };
    }

    impl<const PREFIX: bool, const MODE: u8> AeadInOut for DetachedProbe<PREFIX, MODE> {
        fn encrypt_inout_detached(
            &self,
            _: &Nonce<Self>,
            _: &[u8],
            buffer: InOutBuf<'_, '_, u8>,
        ) -> Result<Tag<Self>> {
            if MODE != OMIT_ENCRYPT_OUTPUT {
                let _ = buffer.into_out_with_copied_in();
            }
            Ok([0x44; 8].into())
        }

        fn decrypt_inout_detached(
            &self,
            _: &Nonce<Self>,
            _: &[u8],
            mut buffer: InOutBuf<'_, '_, u8>,
            tag: &Tag<Self>,
        ) -> Result<()> {
            let in_ptr = buffer.get_in().as_ptr();
            let aliased = core::ptr::eq(in_ptr, buffer.get_out().as_ptr());
            if tag.as_slice() != [0x44; 8]
                && !matches!(
                    (MODE, aliased),
                    (ACCEPT_BAD_TAG_SEPARATE, false) | (ACCEPT_BAD_TAG_ALIASED, true)
                )
            {
                return Err(Error);
            }
            if MODE != OMIT_DECRYPT_OUTPUT {
                let _ = buffer.into_out_with_copied_in();
            }
            Ok(())
        }

        fn decrypt_in_place(
            &self,
            _: &Nonce<Self>,
            _: &[u8],
            buffer: &mut dyn aead::Buffer,
        ) -> Result<()> {
            // Intentionally bypass detached decryption to verify that fail_test
            // checks both detached paths rather than relying on the wrapper.
            let len = buffer.len();
            let body_len = len.checked_sub(8).ok_or(Error)?;
            let bytes = buffer.as_mut();
            let tag = if PREFIX {
                &bytes[..8]
            } else {
                &bytes[body_len..]
            };
            if tag != [0x44; 8] {
                return Err(Error);
            }
            if PREFIX {
                bytes.copy_within(8.., 0);
            }
            buffer.truncate(body_len);
            Ok(())
        }
    }

    fn vector(ciphertext: &'static [u8]) -> aead::dev::TestVector {
        aead::dev::TestVector {
            key: b"eightkey",
            nonce: b"12345678",
            aad: b"",
            plaintext: b"\x00\x01\x02\x03",
            ciphertext,
        }
    }

    #[test]
    fn positive_vectors_check_missing_writes_in_both_directions() {
        use aead::dev::pass_test;
        let prefix = vector(b"DDDDDDDD\x00\x01\x02\x03");
        let postfix = vector(b"\x00\x01\x02\x03DDDDDDDD");
        for got in [
            pass_test::<DetachedProbe<true, OMIT_ENCRYPT_OUTPUT>>(&prefix),
            pass_test::<DetachedProbe<false, OMIT_ENCRYPT_OUTPUT>>(&postfix),
        ] {
            assert_eq!(got, Err("encrypt_inout_detached: ciphertext mismatch"));
        }
        for got in [
            pass_test::<DetachedProbe<true, OMIT_DECRYPT_OUTPUT>>(&prefix),
            pass_test::<DetachedProbe<false, OMIT_DECRYPT_OUTPUT>>(&postfix),
        ] {
            assert_eq!(got, Err("decrypt_inout_detached: plaintext mismatch"));
        }
    }

    #[test]
    fn failed_vectors_check_direct_alias_and_separate_output_for_both_layouts() {
        use aead::dev::fail_test;
        let prefix = vector(b"XDDDDDDD\x00\x01\x02\x03");
        let postfix = vector(b"\x00\x01\x02\x03DDDDDDDX");
        for got in [
            fail_test::<DetachedProbe<true, ACCEPT_BAD_TAG_SEPARATE>>(&prefix),
            fail_test::<DetachedProbe<false, ACCEPT_BAD_TAG_SEPARATE>>(&postfix),
        ] {
            assert_eq!(
                got,
                Err("decrypt_inout_detached: separate-output decryption must return error")
            );
        }
        for got in [
            fail_test::<DetachedProbe<true, ACCEPT_BAD_TAG_ALIASED>>(&prefix),
            fail_test::<DetachedProbe<false, ACCEPT_BAD_TAG_ALIASED>>(&postfix),
        ] {
            assert_eq!(
                got,
                Err("decrypt_inout_detached: in-place decryption must return error")
            );
        }
        let short = vector(b"short");
        assert_eq!(
            fail_test::<DetachedProbe<true, ACCEPT_BAD_TAG_SEPARATE>>(&short),
            Ok(())
        );
        assert_eq!(
            fail_test::<DetachedProbe<false, ACCEPT_BAD_TAG_ALIASED>>(&short),
            Ok(())
        );
    }

    #[test]
    #[allow(
        unnameable_test_items,
        reason = "invoke generated tests under catch_unwind"
    )]
    fn generated_tests_reject_an_empty_blobby_corpus() {
        aead::new_pass_test!(empty_pass, "empty", PrefixDummyAead);
        aead::new_fail_test!(empty_fail, "empty", PostfixDummyAead);
        for generated_test in [empty_pass, empty_fail] {
            let err = std::panic::catch_unwind(generated_test).unwrap_err();
            assert_eq!(
                err.downcast_ref::<&str>(),
                Some(&"AEAD test vector corpus is empty")
            );
        }
    }
}

mod wrapper_tests {
    #[cfg(any(feature = "arrayvec", feature = "bytes"))]
    use super::{PostfixDummyAead, PrefixDummyAead};
    use aead::{AeadCore, AeadInOut, Error, Nonce, Result, Tag, TagPosition, consts::U8};
    use core::cell::Cell;
    use inout::InOutBuf;

    #[derive(Default)]
    struct Probe<const PREFIX: bool> {
        calls: Cell<usize>,
        reject: bool,
        mutate: bool,
    }

    impl<const PREFIX: bool> AeadCore for Probe<PREFIX> {
        type NonceSize = U8;
        type TagSize = U8;
        const TAG_POSITION: TagPosition = if PREFIX {
            TagPosition::Prefix
        } else {
            TagPosition::Postfix
        };
    }

    impl<const PREFIX: bool> AeadInOut for Probe<PREFIX> {
        fn encrypt_inout_detached(
            &self,
            _: &Nonce<Self>,
            _: &[u8],
            mut buffer: InOutBuf<'_, '_, u8>,
        ) -> Result<Tag<Self>> {
            self.calls.set(self.calls.get() + 1);
            assert_eq!(buffer.get_in(), b"abcdef");
            if self.mutate || !self.reject {
                buffer.get_out()[0] = b'!';
            }
            if self.reject {
                Err(Error)
            } else {
                Ok(Tag::<Self>::default())
            }
        }

        fn decrypt_inout_detached(
            &self,
            _: &Nonce<Self>,
            _: &[u8],
            _: InOutBuf<'_, '_, u8>,
            _: &Tag<Self>,
        ) -> Result<()> {
            panic!("short ciphertext must not reach the cipher")
        }
    }

    fn failed_encryption<const PREFIX: bool>(buffer: &mut dyn aead::Buffer) {
        for (mutate, expected) in [(false, b"abcdef"), (true, b"!bcdef")] {
            buffer.truncate(0);
            buffer.extend_from_slice(b"abcdef").unwrap();
            let cipher = Probe::<PREFIX> {
                reject: true,
                mutate,
                ..Probe::default()
            };
            assert_eq!(
                cipher.encrypt_in_place(&Nonce::<Probe<PREFIX>>::default(), b"", buffer),
                Err(Error)
            );
            assert_eq!(cipher.calls.get(), 1);
            assert_eq!(buffer.as_ref(), expected);
        }
    }

    #[cfg(feature = "arrayvec")]
    #[test]
    fn fixed_capacity_errors_precede_detached_encryption() {
        fn check<const PREFIX: bool>() {
            let cipher = Probe::<PREFIX>::default();
            let nonce = Nonce::<Probe<PREFIX>>::default();
            let mut buffer = arrayvec::ArrayVec::<_, 13>::new();
            buffer.try_extend_from_slice(b"abcdef").unwrap();
            assert_eq!(
                cipher.encrypt_in_place(&nonce, b"", &mut buffer),
                Err(Error)
            );
            assert_eq!(cipher.calls.get(), 0);
            assert_eq!(buffer.as_slice(), b"abcdef");
            assert_eq!(
                cipher.decrypt_in_place(&nonce, b"", &mut buffer),
                Err(Error)
            );
            assert_eq!(buffer.as_slice(), b"abcdef");
        }

        check::<true>();
        check::<false>();
    }

    #[cfg(feature = "arrayvec")]
    #[test]
    fn detached_error_restores_arrayvec_length_not_cipher_mutations() {
        let mut buffer = arrayvec::ArrayVec::<_, 14>::new();
        failed_encryption::<true>(&mut buffer);
        failed_encryption::<false>(&mut buffer);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn detached_error_restores_vec_length_not_cipher_mutations() {
        let mut buffer = Vec::new();
        failed_encryption::<true>(&mut buffer);
        failed_encryption::<false>(&mut buffer);
    }

    #[cfg(feature = "bytes")]
    #[test]
    fn detached_error_restores_bytes_mut_length_not_cipher_mutations() {
        let mut buffer = bytes::BytesMut::new();
        failed_encryption::<true>(&mut buffer);
        failed_encryption::<false>(&mut buffer);
    }

    #[cfg(any(feature = "arrayvec", feature = "bytes"))]
    fn round_trip<C: AeadInOut + aead::KeyInit>(buffer: &mut dyn aead::Buffer) {
        let cipher = C::new_from_slice(b"eightkey").unwrap();
        let nonce = Nonce::<C>::default();
        let aad = b"example associated data";

        for plaintext in [b"".as_slice(), b"x", b"abcdefgh", b"01234567890123456789"] {
            buffer.truncate(0);
            buffer.extend_from_slice(plaintext).unwrap();
            let mut body = plaintext.to_vec();
            let tag = cipher
                .encrypt_inout_detached(&nonce, aad, body.as_mut_slice().into())
                .unwrap();
            cipher.encrypt_in_place(&nonce, aad, buffer).unwrap();
            let framed = match C::TAG_POSITION {
                TagPosition::Prefix => [tag.as_slice(), body.as_slice()].concat(),
                TagPosition::Postfix => [body.as_slice(), tag.as_slice()].concat(),
            };
            assert_eq!(buffer.as_ref(), framed);
            #[allow(deprecated)]
            aead::AeadInPlace::decrypt_in_place(&cipher, &nonce, aad, buffer).unwrap();
            assert_eq!(buffer.as_ref(), plaintext);
        }
    }

    #[cfg(feature = "arrayvec")]
    #[test]
    fn exact_capacity_and_empty_plaintext_have_correct_framing() {
        let mut buffer = arrayvec::ArrayVec::<_, 28>::new();
        round_trip::<PrefixDummyAead>(&mut buffer);
        round_trip::<PostfixDummyAead>(&mut buffer);
    }

    #[cfg(feature = "bytes")]
    #[test]
    fn bytes_mut_retains_prefix_and_postfix_framing() {
        let mut buffer = bytes::BytesMut::new();
        round_trip::<PrefixDummyAead>(&mut buffer);
        round_trip::<PostfixDummyAead>(&mut buffer);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn allocating_and_legacy_wrappers_preserve_external_dispatch() {
        struct Override;
        impl AeadCore for Override {
            type NonceSize = U8;
            type TagSize = U8;
            const TAG_POSITION: TagPosition = TagPosition::Prefix;
        }
        impl AeadInOut for Override {
            fn encrypt_inout_detached(
                &self,
                _: &Nonce<Self>,
                _: &[u8],
                _: InOutBuf<'_, '_, u8>,
            ) -> Result<Tag<Self>> {
                panic!("must use the external attached wrapper")
            }
            fn decrypt_inout_detached(
                &self,
                _: &Nonce<Self>,
                _: &[u8],
                _: InOutBuf<'_, '_, u8>,
                _: &Tag<Self>,
            ) -> Result<()> {
                panic!("must use the external attached wrapper")
            }
            fn encrypt_in_place(
                &self,
                _: &Nonce<Self>,
                aad: &[u8],
                buffer: &mut dyn aead::Buffer,
            ) -> Result<()> {
                assert_eq!(aad, b"override");
                buffer.extend_from_slice(b"!")
            }
            fn decrypt_in_place(
                &self,
                _: &Nonce<Self>,
                aad: &[u8],
                buffer: &mut dyn aead::Buffer,
            ) -> Result<()> {
                assert_eq!(aad, b"override");
                if let Some(b'!') = buffer.as_ref().last() {
                    buffer.truncate(buffer.len() - 1);
                    Ok(())
                } else {
                    Err(Error)
                }
            }
        }

        use aead::{Aead, Payload};
        let cipher = Override;
        let nonce = Nonce::<Override>::default();
        let aad = b"override";
        let framed = cipher.encrypt(&nonce, Payload { msg: b"x", aad }).unwrap();
        assert_eq!(framed, b"x!");
        // This framing override accepts shorter messages than the default tag size.
        assert_eq!(
            cipher
                .decrypt(&nonce, Payload { msg: &framed, aad })
                .unwrap(),
            b"x"
        );
        assert_eq!(
            cipher.decrypt(&nonce, Payload { msg: b"x", aad }),
            Err(Error)
        );
        let mut in_place = b"x".to_vec();
        #[allow(deprecated)]
        aead::AeadInPlace::encrypt_in_place(&cipher, &nonce, aad, &mut in_place).unwrap();
        assert_eq!(in_place, framed);
    }
}

use super::*;
use consts::{U0, U1, U12};
use core::cell::Cell;

// A deterministic stand-in that exercises adapter dispatch, not cryptography.
#[derive(Default)]
pub(crate) struct TestAead {
    pub(crate) encryptions: Cell<usize>,
}

impl AeadCore for TestAead {
    type NonceSize = U12;
    type TagSize = U1;
    type CiphertextOverhead = U0;
}

fn tag(nonce: &Nonce<TestAead>, aad: &[u8], msg: &[u8]) -> Tag<TestAead> {
    let byte = nonce
        .iter()
        .chain(aad)
        .chain(msg)
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    Tag::<TestAead>::from([byte])
}

fn transform(msg: &mut [u8]) {
    for byte in msg {
        *byte ^= 1;
    }
}

impl AeadInPlace for TestAead {
    fn encrypt_in_place_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        msg: &mut [u8],
    ) -> Result<Tag<Self>> {
        self.encryptions.set(self.encryptions.get() + 1);
        transform(msg);
        if aad == b"reject encryption" {
            return Err(Error);
        }
        Ok(tag(nonce, aad, msg))
    }

    fn decrypt_in_place_detached(
        &self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        msg: &mut [u8],
        expected_tag: &Tag<Self>,
    ) -> Result<()> {
        if &tag(nonce, aad, msg) != expected_tag {
            return Err(Error);
        }
        transform(msg);
        Ok(())
    }
}

pub(crate) struct FixedBuffer<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FixedBuffer<N> {
    pub(crate) fn new(msg: &[u8]) -> Self {
        let mut bytes = [0; N];
        bytes[..msg.len()].copy_from_slice(msg);
        Self {
            bytes,
            len: msg.len(),
        }
    }
}

impl<const N: usize> AsRef<[u8]> for FixedBuffer<N> {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl<const N: usize> AsMut<[u8]> for FixedBuffer<N> {
    fn as_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[..self.len]
    }
}

impl<const N: usize> Buffer for FixedBuffer<N> {
    fn extend_from_slice(&mut self, other: &[u8]) -> Result<()> {
        // Allow partial append to exercise the adapter's rollback.
        let n = other.len().min(N - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&other[..n]);
        self.len += n;
        if n == other.len() {
            Ok(())
        } else {
            Err(Error)
        }
    }

    fn truncate(&mut self, len: usize) {
        self.len = self.len.min(len);
    }
}

struct StatefulAead(TestAead);

impl AeadCore for StatefulAead {
    type NonceSize = U12;
    type TagSize = U1;
    type CiphertextOverhead = U0;
}

impl AeadMutInPlace for StatefulAead {
    fn encrypt_in_place_detached(
        &mut self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        msg: &mut [u8],
    ) -> Result<Tag<Self>> {
        AeadInPlace::encrypt_in_place_detached(&self.0, nonce, aad, msg)
    }

    fn decrypt_in_place_detached(
        &mut self,
        nonce: &Nonce<Self>,
        aad: &[u8],
        msg: &mut [u8],
        tag: &Tag<Self>,
    ) -> Result<()> {
        AeadInPlace::decrypt_in_place_detached(&self.0, nonce, aad, msg, tag)
    }
}

#[test]
fn aead_in_place_trait_objects_use_combined_operations() {
    let cipher = TestAead::default();
    let cipher: &dyn AeadInPlace<NonceSize = U12, TagSize = U1, CiphertextOverhead = U0> = &cipher;
    let mut buffer = FixedBuffer::<3>::new(b"ok");
    cipher
        .encrypt_in_place(&Nonce::<TestAead>::default(), b"aad", &mut buffer)
        .unwrap();
    assert_eq!(buffer.len(), 3);
    cipher
        .decrypt_in_place(&Nonce::<TestAead>::default(), b"aad", &mut buffer)
        .unwrap();
    assert_eq!(buffer.as_ref(), b"ok");
}

#[test]
fn aead_mut_in_place_trait_objects_use_detached_operations() {
    let mut cipher = StatefulAead(TestAead::default());
    let cipher: &mut dyn AeadMutInPlace<NonceSize = U12, TagSize = U1, CiphertextOverhead = U0> =
        &mut cipher;
    let mut msg = *b"ok";
    let nonce = Nonce::<StatefulAead>::default();
    let tag = cipher
        .encrypt_in_place_detached(&nonce, b"aad", &mut msg)
        .unwrap();
    cipher
        .decrypt_in_place_detached(&nonce, b"aad", &mut msg, &tag)
        .unwrap();
    assert_eq!(&msg, b"ok");
}

#[test]
fn postfix_capacity_error_preserves_plaintext_and_skips_cipher() {
    let cipher = TestAead::default();
    let mut full = FixedBuffer::<2>::new(b"ok");
    let nonce = Nonce::<TestAead>::default();
    assert_eq!(
        AeadInPlace::encrypt_in_place(&cipher, &nonce, b"", &mut full),
        Err(Error)
    );
    assert_eq!(full.as_ref(), b"ok");
    assert_eq!(cipher.encryptions.get(), 0);

    let mut cipher = StatefulAead(cipher);
    assert_eq!(cipher.encrypt_in_place(&nonce, b"", &mut full), Err(Error));
    assert_eq!(full.as_ref(), b"ok");
    assert_eq!(cipher.0.encryptions.get(), 0);
}

#[test]
fn postfix_error_removes_partial_or_reserved_tag_bytes() {
    let mut buffer = FixedBuffer::<3>::new(b"ok");
    assert_eq!(
        encrypt_with_postfix_tag::<consts::U2>(&mut buffer, |_| panic!("must not encrypt")),
        Err(Error)
    );
    assert_eq!(buffer.as_ref(), b"ok");

    let cipher = TestAead::default();
    assert_eq!(
        AeadInPlace::encrypt_in_place(
            &cipher,
            &Nonce::<TestAead>::default(),
            b"reject encryption",
            &mut buffer
        ),
        Err(Error)
    );
    assert_eq!(buffer.len(), 2);
    assert_eq!(cipher.encryptions.get(), 1);
}

#[cfg(feature = "rand_core")]
#[test]
fn generate_nonce_remains_available_on_concrete_types() {
    struct TestRng;

    impl CryptoRng for TestRng {}

    impl RngCore for TestRng {
        fn next_u32(&mut self) -> u32 {
            0x0303_0303
        }

        fn next_u64(&mut self) -> u64 {
            0x0303_0303_0303_0303
        }

        fn fill_bytes(&mut self, dest: &mut [u8]) {
            dest.fill(3);
        }

        fn try_fill_bytes(
            &mut self,
            dest: &mut [u8],
        ) -> core::result::Result<(), rand_core::Error> {
            self.fill_bytes(dest);
            Ok(())
        }
    }

    assert_eq!(TestAead::generate_nonce(TestRng).as_slice(), &[3; 12]);
}

#[cfg(any(feature = "arrayvec", feature = "heapless"))]
#[test]
fn shipped_fixed_buffers_reject_insufficient_tag_space() {
    let cipher = TestAead::default();
    let nonce = Nonce::<TestAead>::default();

    fn check(cipher: &TestAead, nonce: &Nonce<TestAead>, full: &mut dyn Buffer) {
        full.extend_from_slice(b"ok").unwrap();
        assert_eq!(
            AeadInPlace::encrypt_in_place(cipher, nonce, b"", full),
            Err(Error)
        );
        assert_eq!(full.as_ref(), b"ok");
        assert_eq!(cipher.encryptions.get(), 0);
    }

    #[cfg(feature = "arrayvec")]
    check(&cipher, &nonce, &mut arrayvec::ArrayVec::<u8, 2>::new());
    #[cfg(feature = "heapless")]
    check(&cipher, &nonce, &mut heapless::Vec::<u8, 2>::new());
}

#[test]
fn legacy_mutable_overrides_can_keep_their_generic_signatures() {
    struct Combined(StatefulAead);

    impl AeadCore for Combined {
        type NonceSize = U12;
        type TagSize = U1;
        type CiphertextOverhead = U0;
    }

    impl AeadMutInPlace for Combined {
        fn encrypt_in_place(
            &mut self,
            _: &Nonce<Self>,
            _: &[u8],
            b: &mut impl Buffer,
        ) -> Result<()> {
            b.extend_from_slice(b"x")?;
            b.as_mut().rotate_right(1);
            Ok(())
        }

        fn decrypt_in_place(
            &mut self,
            _: &Nonce<Self>,
            _: &[u8],
            b: &mut impl Buffer,
        ) -> Result<()> {
            if b.as_ref().first() != Some(&b'x') {
                return Err(Error);
            }
            b.as_mut().rotate_left(1);
            b.truncate(b.len() - 1);
            Ok(())
        }

        fn encrypt_in_place_detached(
            &mut self,
            nonce: &Nonce<Self>,
            aad: &[u8],
            msg: &mut [u8],
        ) -> Result<Tag<Self>> {
            self.0.encrypt_in_place_detached(nonce, aad, msg)
        }

        fn decrypt_in_place_detached(
            &mut self,
            nonce: &Nonce<Self>,
            aad: &[u8],
            msg: &mut [u8],
            tag: &Tag<Self>,
        ) -> Result<()> {
            self.0.decrypt_in_place_detached(nonce, aad, msg, tag)
        }
    }

    let mut cipher = Combined(StatefulAead(TestAead::default()));
    let nonce = Nonce::<Combined>::default();
    let mut buffer = FixedBuffer::<3>::new(b"ok");
    cipher.encrypt_in_place(&nonce, b"", &mut buffer).unwrap();
    assert_eq!(buffer.as_ref(), b"xok");
    cipher.decrypt_in_place(&nonce, b"", &mut buffer).unwrap();
    assert_eq!(buffer.as_ref(), b"ok");

    #[cfg(feature = "alloc")]
    {
        let msg: &[u8] = b"ok";
        let combined = cipher.encrypt(&nonce, msg).unwrap();
        assert_eq!(combined, b"xok");
        assert_eq!(cipher.decrypt(&nonce, combined.as_slice()).unwrap(), b"ok");
    }
}

use super::*;
use crate::tests::{FixedBuffer, TestAead};

#[test]
fn le31_preserves_full_counter_and_final_flag() {
    let prefix = Nonce::<TestAead, StreamLE31<TestAead>>::from([0xa5; 8]);
    let stream = StreamLE31::from_aead(TestAead::default(), &prefix);

    for (position, bytes) in [
        (0, [0, 0, 0, 0]),
        (0x0fff_ffff, [0xff, 0xff, 0xff, 0x0f]),
        (0x1000_0000, [0, 0, 0, 0x10]),
        (0x7fff_ffff, [0xff, 0xff, 0xff, 0x7f]),
    ] {
        for last in [false, true] {
            let mut expected = bytes;
            expected[3] |= (last as u8) << 7;
            let nonce = stream.aead_nonce(position, last).unwrap();
            assert_eq!(&nonce[..8], &prefix[..]);
            assert_eq!(&nonce[8..], &expected);
        }
    }

    for last in [false, true] {
        let mut buffer = FixedBuffer::<3>::new(b"ok");
        assert_eq!(
            stream.encrypt_in_place(0x8000_0000, last, b"", &mut buffer),
            Err(Error)
        );
        assert_eq!(
            stream.decrypt_in_place(0x8000_0000, last, b"", &mut buffer),
            Err(Error)
        );
        #[cfg(feature = "alloc")]
        {
            let payload: &[u8] = b"ok";
            assert_eq!(stream.encrypt(0x8000_0000, last, payload), Err(Error));
            assert_eq!(stream.decrypt(0x8000_0000, last, payload), Err(Error));
        }
        assert_eq!(buffer.as_ref(), b"ok");
        assert_eq!(stream.aead.encryptions.get(), 0);
    }
}

#[test]
fn both_formats_reserve_their_maximum_position_for_the_final_block() {
    macro_rules! check {
        ($stream:ty) => {{
            let prefix = Nonce::<TestAead, $stream>::default();
            // This cipher deliberately does not implement KeyInit.
            let mut enc = Encryptor::<TestAead, $stream>::from_aead(TestAead::default(), &prefix);
            let mut dec = Decryptor::<TestAead, $stream>::from_aead(TestAead::default(), &prefix);
            let max = <$stream as StreamPrimitive<TestAead>>::COUNTER_MAX;
            enc.position = Some(max);
            dec.position = Some(max);

            let mut buffer = FixedBuffer::<3>::new(b"ok");
            assert_eq!(enc.encrypt_next_in_place(b"aad", &mut buffer), Err(Error));
            assert_eq!(buffer.as_ref(), b"ok");
            enc.encrypt_last_in_place(b"aad", &mut buffer).unwrap();
            assert_eq!(dec.decrypt_next_in_place(b"aad", &mut buffer), Err(Error));
            dec.decrypt_last_in_place(b"aad", &mut buffer).unwrap();
            assert_eq!(buffer.as_ref(), b"ok");
        }};
    }
    check!(StreamBE32<TestAead>);
    check!(StreamLE31<TestAead>);
}


#[test]
fn capacity_failure_preserves_plaintext_but_disables_stream_encryption() {
    let prefix = Nonce::<TestAead, StreamBE32<TestAead>>::default();
    let mut enc = EncryptorBE32::from_aead(TestAead::default(), &prefix);

    let mut full = FixedBuffer::<2>::new(b"ok");
    assert_eq!(enc.encrypt_next_in_place(b"", &mut full), Err(Error));
    assert_eq!(full.as_ref(), b"ok");
    assert_eq!(enc.stream.aead.encryptions.get(), 0);

    let mut room = FixedBuffer::<3>::new(b"ok");
    assert_eq!(enc.encrypt_next_in_place(b"", &mut room), Err(Error));
    assert_eq!(enc.stream.aead.encryptions.get(), 0);
    assert_eq!(enc.encrypt_last_in_place(b"", &mut room), Err(Error));
    assert_eq!(room.as_ref(), b"ok");
}

#[cfg(feature = "alloc")]
#[test]
fn allocated_encryption_error_disables_further_stream_encryption() {
    let prefix = Nonce::<TestAead, StreamLE31<TestAead>>::default();
    let mut enc = EncryptorLE31::from_aead(TestAead::default(), &prefix);
    let msg: &[u8] = b"ok";
    assert_eq!(
        enc.encrypt_next(Payload {
            msg,
            aad: b"reject encryption"
        }),
        Err(Error)
    );
    assert_eq!(enc.stream.aead.encryptions.get(), 1);
    assert_eq!(enc.encrypt_next(msg), Err(Error));
    assert_eq!(enc.stream.aead.encryptions.get(), 1);
    assert_eq!(enc.encrypt_last(msg), Err(Error));
}

#[test]
fn failed_decryption_can_retry_and_final_block_is_required() {
    let prefix = Nonce::<TestAead, StreamBE32<TestAead>>::default();
    let mut enc = EncryptorBE32::from_aead(TestAead::default(), &prefix);
    let mut dec = DecryptorBE32::from_aead(TestAead::default(), &prefix);

    let mut first = FixedBuffer::<6>::new(b"first");
    enc.encrypt_next_in_place(b"aad", &mut first).unwrap();
    let mut last = FixedBuffer::<5>::new(b"last");
    enc.encrypt_last_in_place(b"aad", &mut last).unwrap();

    assert_eq!(dec.decrypt_next_in_place(b"other", &mut first), Err(Error));
    dec.decrypt_next_in_place(b"aad", &mut first).unwrap();
    assert_eq!(first.as_ref(), b"first");

    assert_eq!(dec.decrypt_next_in_place(b"aad", &mut last), Err(Error));
    dec.decrypt_last_in_place(b"aad", &mut last).unwrap();
    assert_eq!(last.as_ref(), b"last");
}

#[cfg(feature = "alloc")]
#[test]
fn allocating_round_trip_preserves_retry_and_uses_le31_high_positions() {
    let prefix = Nonce::<TestAead, StreamLE31<TestAead>>::default();
    let mut enc = EncryptorLE31::from_aead(TestAead::default(), &prefix);
    let mut dec = DecryptorLE31::from_aead(TestAead::default(), &prefix);
    enc.position = Some(0x1000_0000);
    dec.position = Some(0x1000_0000);

    let msg: &[u8] = b"next";
    let first = enc.encrypt_next(msg).unwrap();
    let last = enc.encrypt_last(msg).unwrap();
    assert_eq!(
        dec.decrypt_next(Payload {
            msg: &first,
            aad: b"other"
        }),
        Err(Error)
    );
    assert_eq!(dec.decrypt_next(first.as_slice()).unwrap(), msg);
    assert_eq!(dec.decrypt_next(last.as_slice()), Err(Error));
    assert_eq!(dec.decrypt_last(last.as_slice()).unwrap(), msg);
}

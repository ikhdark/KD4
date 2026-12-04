#![cfg(feature = "borsh")]
use std::fmt;
extern crate arrayvec;
extern crate borsh;

fn assert_ser<T: borsh::BorshSerialize>(v: &T, expected_bytes: &[u8]) {
    let mut actual_bytes = Vec::new();
    v.serialize(&mut actual_bytes).unwrap();
    assert_eq!(actual_bytes, expected_bytes);
}

fn assert_roundtrip<T: borsh::BorshSerialize + borsh::BorshDeserialize + PartialEq + fmt::Debug>(v: &T) {
    let mut bytes = Vec::new();
    v.serialize(&mut bytes).unwrap();
    let v_de = T::try_from_slice(&bytes).unwrap();
    assert_eq!(*v, v_de);
}

mod array_vec {
    use arrayvec::ArrayVec;
    use super::{assert_ser, assert_roundtrip};

    #[test]
    fn test_empty() {
        let vec = ArrayVec::<u32, 0>::new();
        assert_ser(&vec, b"\0\0\0\0");
        assert_roundtrip(&vec);
    }

    #[test]
    fn test_full() {
        let mut vec = ArrayVec::<u32, 3>::new();
        vec.push(0xdeadbeef);
        vec.push(0x123);
        vec.push(0x456);
        assert_ser(&vec, b"\x03\0\0\0\xef\xbe\xad\xde\x23\x01\0\0\x56\x04\0\0");
        assert_roundtrip(&vec);
    }

    #[test]
    fn test_with_free_capacity() {
        let mut vec = ArrayVec::<u32, 3>::new();
        vec.push(0xdeadbeef);
        assert_ser(&vec, b"\x01\0\0\0\xef\xbe\xad\xde");
        assert_roundtrip(&vec);
    }
}

mod array_string {
    use arrayvec::ArrayString;
    use super::{assert_ser, assert_roundtrip};

    #[test]
    fn test_empty() {
        let string = ArrayString::<0>::new();
        assert_ser(&string, b"\0\0\0\0");
        assert_roundtrip(&string);
    }

    #[test]
    fn test_full() {
        let string = ArrayString::from_byte_string(b"hello world").unwrap();
        assert_ser(&string, b"\x0b\0\0\0hello world");
        assert_roundtrip(&string);
    }

    #[test]
    fn test_with_free_capacity() {
        let string = ArrayString::<16>::from("hello world").unwrap();
        assert_ser(&string, b"\x0b\0\0\0hello world");
        assert_roundtrip(&string);
    }
}

#[test]
fn oversized_vec_checks_the_header_before_decoding_elements() {
    use arrayvec::ArrayVec;
    use borsh::{io, BorshDeserialize};

    struct NeverDecode;
    impl BorshDeserialize for NeverDecode {
        fn deserialize_reader<R: io::Read>(_: &mut R) -> io::Result<Self> {
            panic!("oversized vector must not decode elements");
        }
    }

    for payload in &[&b"\x01\0\0\0z"[..], &b"\xff\xff\xff\xffz"[..]] {
        let mut input = *payload;
        let result = ArrayVec::<NeverDecode, 0>::deserialize_reader(&mut input);
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
        assert_eq!(input, b"z");
    }
}

#[test]
fn string_rejects_wide_length_before_reading_payload() {
    use arrayvec::ArrayString;
    use borsh::{io, BorshDeserialize};

    let mut input = &b"\x01\x00\x01\x00a"[..]; // 65,537 must not be narrowed to one.
    let result = ArrayString::<8>::deserialize_reader(&mut input).unwrap_err();
    assert_eq!(result.kind(), io::ErrorKind::InvalidData);
    assert_eq!(input, b"a");
}

#[test]
fn string_reads_exactly_the_initialized_utf8_prefix() {
    use arrayvec::ArrayString;
    use borsh::{io, BorshDeserialize};

    struct Reader<'a>(&'a [u8], usize);
    impl io::Read for Reader<'_> {
        fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
            let expected = if self.1 == 0 { 4 } else { 2 };
            assert_eq!(dest.len(), expected);
            assert!(dest.iter().all(|&b| b == 0));
            self.1 += 1;
            self.0.read(dest)
        }
    }

    let mut reader = Reader(b"\x02\0\0\0\xc3\xa9remaining", 0);
    assert_eq!(ArrayString::<4096>::deserialize_reader(&mut reader).unwrap().as_str(), "é");
    assert_eq!(reader.0, b"remaining");
    assert_eq!(reader.1, 2);

    assert_eq!(ArrayString::<8>::try_from_slice(b"\x01\0\0\0\xff").unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(ArrayString::<8>::try_from_slice(b"\x02\0\0\0a").is_err());
}

#[test]
fn byte_vector_batches_payload_and_preserves_reader_boundaries() {
    use arrayvec::ArrayVec;
    use borsh::{io, BorshDeserialize};

    struct Reader<'a> {
        input: &'a [u8],
        requests: Vec<usize>,
    }
    impl io::Read for Reader<'_> {
        fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
            self.requests.push(dest.len());
            self.input.read(dest)
        }
    }

    let mut input = 519_u32.to_le_bytes().to_vec();
    input.extend_from_slice(&[42; 519]);
    input.push(65);

    let mut reader = Reader { input: &input, requests: Vec::new() };
    let result = ArrayVec::<u8, 520>::deserialize_reader(&mut reader).unwrap();
    assert_eq!(result.as_slice(), &[42; 519]);
    assert_eq!(reader.input, [65]);
    assert_eq!(reader.requests, [4, 256, 256, 4, 2, 1]);

    assert_eq!(
        ArrayVec::<u8, 520>::try_from_slice(&input[..520]).unwrap_err().kind(),
        io::ErrorKind::InvalidData,
    );

    struct CustomByte(u8);
    impl BorshDeserialize for CustomByte {
        fn deserialize_reader<R: io::Read>(reader: &mut R) -> io::Result<Self> {
            u8::deserialize_reader(reader).map(|v| Self(v + 1))
        }
    }
    let result = ArrayVec::<CustomByte, 520>::try_from_slice(&input[..523]).unwrap();
    assert_eq!(result.len(), 519);
    assert!(result.iter().all(|v| v.0 == 43));
}

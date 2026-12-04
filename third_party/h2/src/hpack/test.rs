use super::{Encoder, Header};
use bytes::BytesMut;
use http::{HeaderName, HeaderValue};

fn field(name: &'static str, value: &'static str, sensitive: bool) -> Header<Option<HeaderName>> {
    let mut value = HeaderValue::from_static(value);
    value.set_sensitive(sensitive);
    Header::Field {
        name: Some(HeaderName::from_static(name)),
        value,
    }
}

#[test]
fn exact_table_matches_preserve_never_indexed_representation() {
    let mut encoder = Encoder::default();
    let mut wire = BytesMut::new();

    encoder.encode([field("accept-encoding", "gzip, deflate", true)], &mut wire);
    assert_eq!(wire[0] & 0xf0, 0x10);

    wire.clear();
    encoder.encode([field("x-example", "value", false)], &mut wire);
    assert_eq!(wire[0] & 0xc0, 0x40);
    wire.clear();
    encoder.encode([field("x-example", "value", true)], &mut wire);
    assert_eq!(wire[0] & 0xf0, 0x10);

    wire.clear();
    encoder.encode([field("x-example", "value", false)], &mut wire);
    assert_eq!(wire.len(), 1);
    assert_ne!(wire[0] & 0x80, 0);
}

#[test]
fn empty_static_value_uses_static_index() {
    let mut wire = BytesMut::new();
    let mut encoder = Encoder::default();
    encoder.encode([field("accept", "", false)], &mut wire);
    assert_eq!(&wire[..], &[0x80 | 19]);
    wire.clear();
    encoder.encode(
        [Header::Path(crate::hpack::BytesStr::from_static("/"))],
        &mut wire,
    );
    assert_eq!(&wire[..], &[0x80 | 4]);
    wire.clear();
    encoder.encode([field("accept", "", true)], &mut wire);
    assert_eq!(wire[0] & 0xf0, 0x10);
}

#[test]
fn scratch_reclaims_small_continuation_buffers_but_does_not_retain_large_ones() {
    for (original, retained) in [(16 * 1024, true), (128 * 1024, false)] {
        let mut scratch = BytesMut::with_capacity(original);
        scratch.resize(original, 0);
        let original_capacity = scratch.capacity();
        drop(scratch.split_to(original - 16));
        assert!(scratch.capacity() < original_capacity);
        let mut encoder = Encoder::default();
        encoder.return_scratch(scratch, original_capacity);
        let next = encoder.take_scratch();
        assert!(next.is_empty());
        assert_eq!(next.capacity() >= original_capacity, retained);
    }
}

#[test]
fn chooses_raw_for_expansion_and_writes_long_huffman_prefix() {
    let mut wire = BytesMut::new();
    let mut encoder = Encoder::default();
    let raw = "\\".repeat(64);
    let compressed = "a".repeat(256);

    for (text, expected_huffman) in [(raw, false), (compressed, true)] {
        wire.clear();
        let value = HeaderValue::from_str(&text).unwrap();
        encoder.encode(
            [Header::Field {
                name: Some(http::header::ACCEPT),
                value,
            }],
            &mut wire,
        );
        assert_eq!(wire[1] & 0x80 != 0, expected_huffman);
        if expected_huffman {
            assert_eq!(wire[1] & 0x7f, 127);
            assert!(wire.len() < 256);
        } else {
            assert_eq!(wire.len(), 66);
            assert_eq!(&wire[2..], text.as_bytes());
        }
    }
}

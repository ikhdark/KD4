#![cfg(all(feature = "avif", feature = "avif-native"))]

use std::ops::Range;

use image::codecs::avif::{AvifDecoder, AvifEncoder};
use image::{ColorType, ExtendedColorType, ImageDecoder, ImageEncoder, ImageError};

const WIDTH: u32 = 16;
const HEIGHT: u32 = 16;
const ALPHA: u8 = 128;

#[test]
fn selected_alpha_with_unknown_essential_property_is_rejected() {
    let mut original = Vec::new();
    let rgba = [31, 89, 147, ALPHA].repeat((WIDTH * HEIGHT) as usize);
    AvifEncoder::new_with_speed_quality(&mut original, 10, 100)
        .write_image(&rgba, WIDTH, HEIGHT, ExtendedColorType::Rgba8)
        .unwrap();

    let mut extended = original.clone();
    let association = add_alpha_uuid_property(&mut extended);

    let expected = read_rgba(&original);
    // Encoder output is lossy; check actual translucent alpha, not exact source RGB.
    assert!(expected.chunks_exact(4).all(|p| p[3].abs_diff(ALPHA) <= 4));
    assert_eq!(read_rgba(&extended), expected);

    // The same well-formed container now requires support for the extension to use alpha.
    extended[association] |= 0x80;
    assert!(
        matches!(
            AvifDecoder::new(extended.as_slice()),
            Err(ImageError::Decoding(_))
        ),
        "a selected alpha item with an unsupported essential property must fail decoding"
    );
}

fn read_rgba(avif: &[u8]) -> Vec<u8> {
    let decoder = AvifDecoder::new(avif).unwrap();
    assert_eq!(decoder.dimensions(), (WIDTH, HEIGHT));
    assert_eq!(decoder.color_type(), ColorType::Rgba8);
    let mut pixels = vec![0; (WIDTH * HEIGHT * 4) as usize];
    decoder.read_image(&mut pixels).unwrap();
    pixels
}

// Edit only the short box headers and v0 tables emitted by this test's encoder.
// The UUID user type defines a private, opaque one-byte item property.
fn add_alpha_uuid_property(avif: &mut Vec<u8>) -> usize {
    let meta = find_box(avif, 0..avif.len(), b"meta");
    let mdat = find_box(avif, 0..avif.len(), b"mdat");
    assert!(meta.end <= mdat.start);
    assert_eq!(u32_at(avif, meta.start + 8), 0);
    let meta_children = meta.start + 12..meta.end;

    let primary = find_box(avif, meta_children.clone(), b"pitm");
    assert_eq!(u32_at(avif, primary.start + 8), 0);
    let primary_id = u16_at(avif, primary.start + 12);
    let iref = find_box(avif, meta_children.clone(), b"iref");
    assert_eq!(u32_at(avif, iref.start + 8), 0);
    let auxl = find_box(avif, iref.start + 12..iref.end, b"auxl");
    assert_eq!(auxl.len(), 14);
    let alpha_id = u16_at(avif, auxl.start + 8);
    assert_ne!(primary_id, alpha_id);
    assert_eq!(u16_at(avif, auxl.start + 10), 1);
    assert_eq!(u16_at(avif, auxl.start + 12), primary_id);

    let iprp = find_box(avif, meta_children.clone(), b"iprp");
    let ipco = find_box(avif, iprp.start + 8..iprp.end, b"ipco");
    let ipma = find_box(avif, iprp.start + 8..iprp.end, b"ipma");
    assert!(ipco.end <= ipma.start);
    let index = u8::try_from(boxes(avif, ipco.start + 8..ipco.end).count() + 1).unwrap();
    assert!(index < 0x80);

    // v0 ipma (flags=0) uses 16-bit item IDs and 7-bit property indices.
    assert_eq!(u32_at(avif, ipma.start + 8), 0);
    let mut entry = ipma.start + 16;
    let mut alpha_count = None;
    for _ in 0..u32_at(avif, ipma.start + 12) {
        if u16_at(avif, entry) == alpha_id {
            assert!(alpha_count.replace(entry + 2).is_none());
        }
        entry += 3 + usize::from(avif[entry + 2]);
        assert!(entry <= ipma.end);
    }
    assert_eq!(entry, ipma.end);
    let alpha_count = alpha_count.unwrap();
    let insert_association = alpha_count + 1 + usize::from(avif[alpha_count]);
    avif[alpha_count] = avif[alpha_count].checked_add(1).unwrap();

    let mut property = b"\0\0\0\x19uuid".to_vec();
    property.extend_from_slice(&[
        0x23, 0x5c, 0x4d, 0x58, 0x35, 0xe6, 0x47, 0x73, 0x99, 0x59, 0xfd, 0x9d, 0xad, 0x4c, 0x70,
        0x0f,
    ]);
    property.push(1);
    assert_eq!(u32_at(&property, 0) as usize, property.len());
    let growth = property.len() + 1;

    // The insertion shifts mdat but does not change its payload or extent lengths.
    let iloc = find_box(avif, meta_children, b"iloc");
    assert_eq!(u32_at(avif, iloc.start + 8), 0);
    assert_eq!(&avif[iloc.start + 12..iloc.start + 14], &[0x44, 0]);
    assert_eq!(u16_at(avif, iloc.start + 14), 2);
    assert_eq!(iloc.len(), 16 + 2 * 14);
    let mut extent_end = mdat.start + 8;
    for item in [iloc.start + 16, iloc.start + 30] {
        assert_eq!(u16_at(avif, item + 2), 0); // data are in this file
        assert_eq!(u16_at(avif, item + 4), 1);
        let offset = u32_at(avif, item + 6) as usize;
        let length = u32_at(avif, item + 10) as usize;
        assert_eq!(offset, extent_end);
        assert_ne!(length, 0);
        extent_end = offset + length;
        set_u32(avif, item + 6, offset + growth);
    }
    assert_eq!(extent_end, mdat.end);

    set_u32(avif, meta.start, meta.len() + growth);
    set_u32(avif, iprp.start, iprp.len() + growth);
    set_u32(avif, ipco.start, ipco.len() + property.len());
    set_u32(avif, ipma.start, ipma.len() + 1);
    drop(avif.splice(insert_association..insert_association, [index]));
    let association_offset = insert_association + property.len();
    drop(avif.splice(ipco.end..ipco.end, property));
    association_offset
}

fn find_box(data: &[u8], range: Range<usize>, kind: &[u8; 4]) -> Range<usize> {
    boxes(data, range)
        .find(|b| &data[b.start + 4..b.start + 8] == kind)
        .unwrap_or_else(|| panic!("encoder fixture missing box {kind:?}"))
}

fn boxes(data: &[u8], range: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut start = range.start;
    std::iter::from_fn(move || {
        if start == range.end {
            return None;
        }
        assert!(start + 8 <= range.end);
        let size = u32_at(data, start) as usize;
        assert!(size >= 8 && size <= range.end - start);
        let current = start..start + size;
        start = current.end;
        Some(current)
    })
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn set_u32(data: &mut [u8], offset: usize, value: usize) {
    data[offset..offset + 4].copy_from_slice(&u32::try_from(value).unwrap().to_be_bytes());
}

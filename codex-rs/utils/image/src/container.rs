use std::io::Cursor;

use image::ImageDecoder;
use image::ImageFormat;

use super::CheckpointImageInput;
use super::MAX_IMAGE_METADATA_BYTES;

/// Traverse length-delimited PNG chunks without decoding pixels or allocating
/// ancillary payloads. Invalid/truncated containers stop inspection safely.
fn png_chunks(bytes: &[u8]) -> impl Iterator<Item = (&[u8], &[u8], &[u8])> {
    let mut rest = bytes.get(8..).unwrap_or_default();
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let chunk = rest.get(..size.checked_add(12)?)?;
        let kind = &chunk[4..8];
        rest = if kind == b"IEND" { &[] } else { &rest[chunk.len()..] };
        Some((kind, &chunk[8..8 + size], chunk))
    })
}

pub(super) const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

pub(super) fn validated_png_profile(
    bytes: &[u8],
    decoder: &mut impl ImageDecoder,
    checkpoint: &impl Fn() -> std::io::Result<()>,
) -> image::ImageResult<Option<Vec<u8>>> {
    let mut before_idat = true;
    let mut chunks = png_chunks(bytes)
        .enumerate()
        .filter_map(|(index, (kind, data, chunk))| {
            // Keep large chunk tables interruptible, even when no iCCP is found.
            if (index % 1024 == 0 || kind == b"iCCP")
                && let Err(error) = checkpoint()
            {
                return Some(Err(error));
            }
            if kind == b"IDAT" {
                before_idat = false;
            }
            (kind == b"iCCP").then_some(Ok((data, chunk, before_idat)))
        });
    let Some(first) = chunks.next().transpose()? else {
        return Ok(None);
    };
    let profile = decoder.icc_profile().ok().flatten();
    let second = chunks.next().transpose()?;
    if profile.is_some() && second.is_none() {
        // The allocation-limited PNG decoder already bounded this profile.
        return Ok(profile);
    }

    // png 0.18 only expands the first CRC-valid iCCP before IDAT; it
    // silently drops expansion errors. Reuse its accepted size and audit
    // every other candidate, including ignored chunks, against the same
    // cumulative budget.
    let mut accepted_size = profile.as_ref().map(|profile| profile.len() as u64);
    let mut total = 0;
    for candidate in std::iter::once(Ok(first)).chain(second.map(Ok)).chain(chunks) {
        let (data, chunk, before_idat) = candidate?;
        let remaining = MAX_IMAGE_METADATA_BYTES - total;
        let expanded = if let Some(size) = accepted_size
            && before_idat
            && data.len() <= i32::MAX as usize
            && png_icc_crc_matches(chunk, checkpoint)?
        {
            accepted_size = None;
            size
        } else {
            png_icc_expanded_size(data, remaining, checkpoint)?
        };
        if expanded > remaining {
            return Err(image::ImageError::Limits(
                image::error::LimitError::from_kind(
                    image::error::LimitErrorKind::InsufficientMemory,
                ),
            ));
        }
        total += expanded;
    }
    Ok(profile)
}

fn png_icc_crc_matches(
    chunk: &[u8],
    checkpoint: &impl Fn() -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let (body, expected) = chunk.split_at(chunk.len() - 4);
    let mut crc = flate2::Crc::new();
    for block in body[4..].chunks(64 * 1024) {
        checkpoint()?;
        crc.update(block);
    }
    Ok(crc.sum().to_be_bytes() == expected)
}

fn png_icc_expanded_size(
    data: &[u8],
    remaining: u64,
    checkpoint: &impl Fn() -> std::io::Result<()>,
) -> std::io::Result<u64> {
    use std::io::Read;

    let Some(name_end) = data.iter().take(80).position(|byte| *byte == 0) else {
        return Ok(0);
    };
    if !(1..=79).contains(&name_end) || data.get(name_end + 1) != Some(&0) {
        return Ok(0);
    }
    let input = CheckpointImageInput {
        cursor: Cursor::new(&data[name_end + 2..]),
        checkpoint,
    };
    let mut decoder =
        flate2::bufread::ZlibDecoder::new(std::io::BufReader::new(input)).take(remaining + 1);
    let mut expanded = 0;
    let mut output = [0_u8; 8 * 1024];
    loop {
        checkpoint()?;
        let count = decoder.read(&mut output)?;
        if count == 0 {
            return Ok(expanded);
        }
        expanded += count as u64;
    }
}

pub(super) fn png_color_chunks(bytes: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    let mut seen = 0u8;
    for (kind, data, chunk) in png_chunks(bytes) {
        let bit = match kind {
            b"PLTE" | b"IDAT" | b"IEND" => break,
            b"gAMA" if data.len() == 4 && data != [0; 4] => 1,
            b"cHRM" if data.len() == 32 => 2,
            b"sRGB" if matches!(data, [0..=3]) => 4,
            b"cICP" if matches!(data, [_, _, 0, 0..=1]) => 8,
            _ => continue,
        };
        if seen & bit == 0 {
            let mut crc = flate2::Crc::new();
            crc.update(&chunk[4..chunk.len() - 4]);
            if crc.sum().to_be_bytes() != chunk[chunk.len() - 4..] {
                continue;
            }
            result.extend_from_slice(chunk);
            seen |= bit;
        }
    }
    result
}

pub(super) fn image_has_animation(bytes: &[u8], format: ImageFormat) -> bool {
    match format {
        ImageFormat::Png => {
            png_chunks(bytes).any(|(kind, data, _)| kind == b"acTL" && data.len() == 8)
        }
        ImageFormat::WebP => {
            let Some(riff_end) = bytes.get(4..8).and_then(|size| size.try_into().ok())
                .map(u32::from_le_bytes).and_then(|size| (size as usize).checked_add(8))
            else { return false };
            let mut rest = bytes.get(12..riff_end).unwrap_or_default();
            while let Some(header) = rest.first_chunk::<8>() {
                let [_, _, _, _, size_bytes @ ..] = *header;
                let size = u32::from_le_bytes(size_bytes) as usize;
                let Some(chunk) = rest.get(..8usize.saturating_add(size).saturating_add(size % 2))
                else {
                    break;
                };
                if &header[..4] == b"ANIM"
                    || (&header[..4] == b"VP8X" && chunk.get(8).is_some_and(|flags| flags & 2 != 0))
                {
                    return true;
                }
                rest = &rest[chunk.len()..];
            }
            false
        }
        ImageFormat::Gif => gif_has_multiple_frames(bytes),
        _ => false,
    }
}

fn gif_has_multiple_frames(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..13) else {
        return false;
    };
    let color_table = |flags: u8| {
        if flags & 0x80 != 0 {
            3usize << ((flags & 7) + 1)
        } else {
            0
        }
    };
    let mut offset = 13 + color_table(header[10]);
    let mut frames = 0;
    while let Some(marker) = bytes.get(offset) {
        offset += 1;
        match marker {
            0x2c => {
                frames += 1;
                if frames > 1 {
                    return true;
                }
                let Some(descriptor) = bytes.get(offset..offset + 9) else {
                    return false;
                };
                offset += 9 + color_table(descriptor[8]) + 1; // LZW minimum code size
            }
            0x21 => offset += 1, // extension label, followed by sub-blocks
            _ => return false,
        }
        loop {
            let Some(&length) = bytes.get(offset) else {
                return false;
            };
            offset += 1;
            if length == 0 {
                break;
            }
            offset += usize::from(length);
        }
    }
    false
}

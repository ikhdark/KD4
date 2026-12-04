//! This module provides a way to register decoding hooks for image formats not directly supported
//! by this crate.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    io::{BufRead, Read, Seek},
    sync::{Arc, RwLock},
};

use crate::{ImageDecoder, ImageResult};

pub(crate) trait BufReadSeek: BufRead + Seek {}
impl<T: BufRead + Seek> BufReadSeek for T {}

/// Stores ascii lowercase extension to hook mapping.
static DECODING_HOOKS: RwLock<Option<HashMap<OsString, Arc<DecodingHookFn>>>> = RwLock::new(None);

type DetectionHook = (&'static [u8], &'static [u8], OsString);

struct DetectionHooks {
    hooks: Vec<DetectionHook>,
    max_signature_len: usize,
}

static GUESS_FORMAT_HOOKS: RwLock<DetectionHooks> = RwLock::new(DetectionHooks {
    hooks: Vec::new(),
    max_signature_len: 0,
});

/// A guess observes a consistent set of hooks even if more are registered during IO.
pub(crate) struct DetectionSnapshot {
    pub(crate) max_signature_len: usize,
    end: usize,
}

impl DetectionSnapshot {
    pub(crate) fn new() -> Self {
        let hooks = GUESS_FORMAT_HOOKS.read().unwrap();
        Self {
            max_signature_len: hooks.max_signature_len,
            end: hooks.hooks.len(),
        }
    }

    pub(crate) fn detect(&self, prefix: &[u8]) -> Option<OsString> {
        let hooks = GUESS_FORMAT_HOOKS.read().unwrap();
        hooks.hooks[..self.end]
            .iter()
            .find(|(signature, mask, _)| signature_matches(prefix, signature, mask))
            .map(|(_, _, extension)| extension.clone())
    }
}

pub(crate) fn signature_matches(prefix: &[u8], signature: &[u8], mask: &[u8]) -> bool {
    if mask.is_empty() {
        return prefix.starts_with(signature);
    }
    prefix.len() >= signature.len()
        && prefix
            .iter()
            .zip(signature)
            .zip(mask.iter().copied().chain(std::iter::repeat(0xff)))
            .all(|((&byte, &sig), mask)| (byte & mask) == (sig & mask))
}

/// A wrapper around a type-erased trait object that implements `BufRead` and `Seek`.
pub struct GenericReader<'a>(pub(crate) Box<dyn BufReadSeek + 'a>);
impl Read for GenericReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
    fn read_vectored(&mut self, bufs: &mut [std::io::IoSliceMut<'_>]) -> std::io::Result<usize> {
        self.0.read_vectored(bufs)
    }
    fn read_to_end(&mut self, buf: &mut Vec<u8>) -> std::io::Result<usize> {
        self.0.read_to_end(buf)
    }
    fn read_to_string(&mut self, buf: &mut String) -> std::io::Result<usize> {
        self.0.read_to_string(buf)
    }
    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.read_exact(buf)
    }
}
impl BufRead for GenericReader<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.0.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        self.0.consume(amt)
    }
    fn read_until(&mut self, byte: u8, buf: &mut Vec<u8>) -> std::io::Result<usize> {
        self.0.read_until(byte, buf)
    }
    fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        self.0.read_line(buf)
    }
}
impl Seek for GenericReader<'_> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
    fn rewind(&mut self) -> std::io::Result<()> {
        self.0.rewind()
    }
    fn stream_position(&mut self) -> std::io::Result<u64> {
        self.0.stream_position()
    }

    fn seek_relative(&mut self, offset: i64) -> std::io::Result<()> {
        self.0.seek_relative(offset)
    }
}

type DecodingHookFn =
    dyn for<'a> Fn(GenericReader<'a>) -> ImageResult<Box<dyn ImageDecoder + 'a>> + Send + Sync;

/// A function to produce an `ImageDecoder` for a given image format.
pub type DecodingHook = Box<DecodingHookFn>;

pub(crate) fn decoding_hook(extension: &OsStr) -> Option<Arc<DecodingHookFn>> {
    DECODING_HOOKS
        .read()
        .unwrap()
        .as_ref()?
        .get(&extension.to_ascii_lowercase())
        .cloned()
}

/// Register a new decoding hook or returns false if one already exists for the given format.
pub fn register_decoding_hook(extension: OsString, hook: DecodingHook) -> bool {
    let extension = extension.to_ascii_lowercase();
    let mut hooks = DECODING_HOOKS.write().unwrap();
    if hooks.is_none() {
        *hooks = Some(HashMap::new());
    }
    match hooks.as_mut().unwrap().entry(extension) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(Arc::from(hook));
            true
        }
        std::collections::hash_map::Entry::Occupied(_) => false,
    }
}

/// Returns whether a decoding hook has been registered for the given format.
pub fn decoding_hook_registered(extension: &OsStr) -> bool {
    let extension = extension.to_ascii_lowercase();
    DECODING_HOOKS
        .read()
        .unwrap()
        .as_ref()
        .map(|hooks| hooks.contains_key(&extension))
        .unwrap_or(false)
}

/// Registers a format detection hook.
///
/// The signature field holds the magic bytes from the start of the file that must be matched to
/// detect the format. The mask field is optional and can be used to specify which bytes in the
/// signature should be ignored during the detection. A zero mask bit ignores the corresponding
/// bit in both the input and the signature; omitted mask bytes match all bits. Guessing may
/// inspect as many bytes as the longest registered signature.
///
/// # Examples
///
/// ## Using the mask to ignore some bytes
///
/// ```
/// # use image::hooks::register_format_detection_hook;
/// // WebP starts with 'RIFF', four length bytes, and then 'WEBP'.
/// // Use a mask to ignore the length.
/// register_format_detection_hook(
///     "webp".into(),
///     b"RIFF\0\0\0\0WEBP",
///     Some(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]),
/// );
/// ```
///
/// ## Multiple signatures
///
/// ```
/// # use image::hooks::register_format_detection_hook;
/// // JPEG XL has two different signatures: https://en.wikipedia.org/wiki/JPEG_XL
/// // This function should be called twice to register them both.
/// register_format_detection_hook("jxl".into(), &[0xff, 0x0a], None);
/// register_format_detection_hook("jxl".into(),
///      &[0x00, 0x00, 0x00, 0x0c, 0x4a, 0x58, 0x4c, 0x20, 0x0d, 0x0a, 0x87, 0x0a], None,
/// );
/// ```
///
pub fn register_format_detection_hook(
    extension: OsString,
    signature: &'static [u8],
    mask: Option<&'static [u8]>,
) {
    let extension = extension.to_ascii_lowercase();
    let mut hooks = GUESS_FORMAT_HOOKS.write().unwrap();
    hooks
        .hooks
        .push((signature, mask.unwrap_or(&[]), extension));
    hooks.max_signature_len = hooks.max_signature_len.max(signature.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{load_from_memory, ColorType, DynamicImage, ImageReader};
    use std::io::Cursor;

    const MOCK_HOOK_EXTENSION: &str = "MOCKHOOK";

    const MOCK_IMAGE_OUTPUT: [u8; 9] = [255, 0, 0, 0, 255, 0, 0, 0, 255];
    struct MockDecoder {}
    impl ImageDecoder for MockDecoder {
        fn dimensions(&self) -> (u32, u32) {
            ((&MOCK_IMAGE_OUTPUT.len() / 3) as u32, 1)
        }
        fn color_type(&self) -> ColorType {
            ColorType::Rgb8
        }
        fn read_image(self, buf: &mut [u8]) -> ImageResult<()> {
            buf[..MOCK_IMAGE_OUTPUT.len()].copy_from_slice(&MOCK_IMAGE_OUTPUT);
            Ok(())
        }
        fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
            (*self).read_image(buf)
        }
    }
    fn is_mock_decoder_output(image: DynamicImage) -> bool {
        image.as_rgb8().unwrap().as_raw() == &MOCK_IMAGE_OUTPUT
    }

    #[test]
    fn decoding_hook() {
        register_decoding_hook(
            MOCK_HOOK_EXTENSION.into(),
            Box::new(|_| Ok(Box::new(MockDecoder {}))),
        );

        let temp = crate::io::free_functions::tests::TestFile::new("MoCkHoOk", b"");
        let image = ImageReader::open(temp.path()).unwrap().decode().unwrap();

        assert!(is_mock_decoder_output(image));
    }

    #[test]
    fn decoding_hook_can_register_another_hook() {
        let temp = crate::io::free_functions::tests::TestFile::new("ReentrantHookTest", b"");
        assert!(register_decoding_hook(
            "ReentrantHookTest".into(),
            Box::new(|_| {
                assert!(register_decoding_hook(
                    "NestedHookTest".into(),
                    Box::new(|_| Ok(Box::new(MockDecoder {}))),
                ));
                Ok(Box::new(MockDecoder {}))
            }),
        ));

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let path = temp.path().to_owned();
        let worker = std::thread::spawn(move || {
            let image = ImageReader::open(path).unwrap().decode().unwrap();
            done_tx.send(is_mock_decoder_output(image)).unwrap();
        });
        assert!(done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap());
        worker.join().unwrap();
        assert!(decoding_hook_registered("NESTEDhooktest".as_ref()));
    }

    #[test]
    fn hook_receives_the_original_buffer() {
        const HEAD: &[u8] = b"BUF1original buffer contents";
        assert!(register_decoding_hook(
            "OriginalBufferHookTest".into(),
            Box::new(|mut input| {
                assert_eq!(input.fill_buf()?, b"BUF1");
                input.seek_relative(1)?;
                assert_eq!(input.fill_buf()?, b"UF1");
                Ok(Box::new(MockDecoder {}))
            }),
        ));
        register_format_detection_hook("OriginalBufferHookTest".into(), b"BUF1", None);
        let reader = std::io::BufReader::with_capacity(4, Cursor::new(HEAD));
        let image = ImageReader::new(reader)
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap();
        assert!(is_mock_decoder_output(image));
    }

    #[test]
    fn signatures_require_all_bytes_and_respect_masks() {
        let signature = b"SIG\xd5\0\0";
        for end in 0..signature.len() {
            assert!(!signature_matches(&signature[..end], signature, &[]));
            assert!(!signature_matches(
                &signature[..end],
                signature,
                b"\xff\xff\xff\xf0"
            ));
        }
        assert!(signature_matches(signature, signature, &[]));
        assert!(signature_matches(
            b"SIG\xdf\0\0",
            signature,
            b"\xff\xff\xff\xf0"
        ));
        assert!(!signature_matches(
            b"SIG\xef\0\0",
            signature,
            b"\xff\xff\xff\xf0"
        ));
        assert!(!signature_matches(
            b"SIG\xdf\0\x01",
            signature,
            b"\xff\xff\xff\xf0"
        ));
    }

    #[test]
    fn detection_reads_long_registered_signature() {
        const SIGNATURE: &[u8] = b"LONG SIGNATURE FOR A MOCK CODEC";
        let extension = "LongSignatureHookTest";
        assert!(register_decoding_hook(
            extension.into(),
            Box::new(|_| Ok(Box::new(MockDecoder {}))),
        ));
        register_format_detection_hook(extension.into(), SIGNATURE, None);
        for end in 0..SIGNATURE.len() {
            assert!(matches!(
                load_from_memory(&SIGNATURE[..end]),
                Err(crate::ImageError::Unsupported(_))
            ));
        }
        let reader = std::io::BufReader::with_capacity(3, Cursor::new(SIGNATURE));
        let image = ImageReader::new(reader)
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap();
        assert!(is_mock_decoder_output(image));
        assert!(is_mock_decoder_output(load_from_memory(SIGNATURE).unwrap()));
    }

    #[test]
    fn detection_hook() {
        register_decoding_hook(
            MOCK_HOOK_EXTENSION.into(),
            Box::new(|_| Ok(Box::new(MockDecoder {}))),
        );

        register_format_detection_hook(
            MOCK_HOOK_EXTENSION.into(),
            &[b'H', b'E', b'A', b'D', 0, 0, 0, 0, b'M', b'O', b'C', b'K'],
            Some(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]),
        );

        const TEST_INPUT_IMAGE: [u8; 16] = [
            b'H', b'E', b'A', b'D', b'J', b'U', b'N', b'K', b'M', b'O', b'C', b'K', b'm', b'o',
            b'r', b'e',
        ];
        let image = ImageReader::new(Cursor::new(TEST_INPUT_IMAGE))
            .with_guessed_format()
            .unwrap()
            .decode()
            .unwrap();

        assert!(is_mock_decoder_output(image));

        let image_via_free_function = load_from_memory(&TEST_INPUT_IMAGE).unwrap();
        assert!(is_mock_decoder_output(image_via_free_function));
    }
}

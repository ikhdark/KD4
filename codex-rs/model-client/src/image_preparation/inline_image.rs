//! Process inline images and share bounded results and concurrent conversions.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageUrlKind;
use codex_protocol::models::classify_image_url;
use codex_utils_image::ImageProcessingError;
use codex_utils_image::PromptImageMode;
use codex_utils_image::PromptImageResizeLimits;
use codex_utils_image::load_data_url_for_prompt;
use sha2::Digest;
use sha2::Sha256;

use super::{IMAGE_PROCESSING_ERROR_PLACEHOLDER, PROJECTION_CACHE_BYTES};

struct PreparedImage {
    fingerprint: u64,
    source: Box<str>,
    detail: Option<ImageDetail>,
    output: String,
    notice: Option<String>,
    bytes: usize,
}
type PreparedImageCache = Mutex<VecDeque<Arc<PreparedImage>>>;
static PREPARED_IMAGES: OnceLock<PreparedImageCache> = OnceLock::new();
enum FlightImage {
    Prepared(Arc<PreparedImage>),
    Failed { source: Box<str>, error: Arc<ImagePreparationError> },
}
type ImageFlight = Mutex<Option<FlightImage>>;
type ImageFlights = HashMap<([u8; 32], u8), Weak<ImageFlight>>;
static IMAGE_FLIGHTS: OnceLock<Mutex<ImageFlights>> = OnceLock::new();

const IMAGE_TOO_LARGE_PLACEHOLDER: &str =
    "image content omitted because it exceeded the supported size limit; use a smaller image";
const REMOTE_IMAGE_URL_PLACEHOLDER: &str =
    "image content omitted because remote image URLs are not supported";
const UNSUPPORTED_IMAGE_URL_PLACEHOLDER: &str =
    "image content omitted because only inline base64 data URLs are supported";
const ANIMATION_NOT_ANALYZED: &str = "This image contains animation. Only a static first/default image is inspected; other animation frames have not been analyzed.";
/// The refusal of an image that is neither remote nor an inline base64 data URL.
pub const ONLY_INLINE_BASE64_IMAGES: &str = "only inline base64 image data URLs are supported";

const LOW_DETAIL_LIMITS: PromptImageResizeLimits = PromptImageResizeLimits {
    max_dimension: 512,
    max_patches: 256,
};
const HIGH_DETAIL_LIMITS: PromptImageResizeLimits = PromptImageResizeLimits {
    max_dimension: 2048,
    max_patches: 2_500,
};
const ORIGINAL_DETAIL_LIMITS: PromptImageResizeLimits = PromptImageResizeLimits {
    max_dimension: 6000,
    max_patches: 10_000,
};
#[derive(Debug, thiserror::Error)]
pub(super) enum ImagePreparationError {
    #[error("remote image URLs are not supported")]
    RemoteUrlUnsupported,
    #[error("{}", ONLY_INLINE_BASE64_IMAGES)]
    RepresentationUnsupported,
    #[error(transparent)]
    Processing(#[from] ImageProcessingError),
}

impl ImagePreparationError {
    pub(super) fn placeholder(&self) -> &'static str {
        match self {
            ImagePreparationError::RemoteUrlUnsupported => REMOTE_IMAGE_URL_PLACEHOLDER,
            ImagePreparationError::RepresentationUnsupported => UNSUPPORTED_IMAGE_URL_PLACEHOLDER,
            ImagePreparationError::Processing(ImageProcessingError::ImageTooLarge { .. }) => {
                IMAGE_TOO_LARGE_PLACEHOLDER
            }
            ImagePreparationError::Processing(_) => IMAGE_PROCESSING_ERROR_PLACEHOLDER,
        }
    }
}

fn original_detail_resized(source: (u32, u32), delivered: (u32, u32)) -> String {
    format!(
        "Original-detail image resized from {}x{} to {}x{} to satisfy image safety limits; exact source resolution was not delivered.",
        source.0, source.1, delivered.0, delivered.1,
    )
}

fn image_fingerprint(source: &str) -> u64 {
    // This is only a bounded-cost candidate filter, not a content identity.
    // Exact source equality is always checked after releasing the cache lock.
    const SAMPLE: usize = 64;
    let bytes = source.as_bytes();
    let mut hasher = DefaultHasher::new();
    bytes.len().hash(&mut hasher);
    if bytes.len() <= SAMPLE * 3 {
        bytes.hash(&mut hasher);
    } else {
        let middle = (bytes.len() - SAMPLE) / 2;
        bytes[..SAMPLE].hash(&mut hasher);
        bytes[middle..middle + SAMPLE].hash(&mut hasher);
        bytes[bytes.len() - SAMPLE..].hash(&mut hasher);
    }
    hasher.finish()
}

fn matching_images(
    entries: &VecDeque<Arc<PreparedImage>>,
    fingerprint: u64,
    detail: Option<ImageDetail>,
) -> impl Iterator<Item = &Arc<PreparedImage>> {
    entries.iter().filter(move |entry| entry.fingerprint == fingerprint && entry.detail == detail)
}

fn prepared_image_candidates(
    cache: &PreparedImageCache,
    fingerprint: u64,
    detail: Option<ImageDetail>,
) -> Vec<Arc<PreparedImage>> {
    let entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    matching_images(&entries, fingerprint, detail).cloned().collect()
}

fn remember_prepared_image(cache: &PreparedImageCache, prepared: Arc<PreparedImage>) {
    loop {
        let candidates = prepared_image_candidates(cache, prepared.fingerprint, prepared.detail);
        if candidates.iter().any(|candidate| candidate.source == prepared.source) {
            return;
        }
        let mut evicted = Vec::new();
        let mut entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A same-key insert may have raced the out-of-lock equality check.
        // Retained candidate Arcs make the pointer check immune to reuse.
        if !matching_images(&entries, prepared.fingerprint, prepared.detail)
            .map(Arc::as_ptr)
            .eq(candidates.iter().map(Arc::as_ptr))
        {
            continue;
        }
        while entries.iter().map(|entry| entry.bytes).sum::<usize>().saturating_add(prepared.bytes)
            > PROJECTION_CACHE_BYTES || entries.len() >= 128
        {
            if let Some(entry) = entries.pop_front() {
                evicted.push(entry);
            }
        }
        entries.push_back(prepared);
        drop(entries);
        return;
    }
}

fn image_flight(source: &str, detail: Option<ImageDetail>) -> Arc<ImageFlight> {
    // Full hashing is needed only for misses. It prevents the bounded sample
    // hash used for candidate lookup from coupling unrelated conversions.
    let key = (Sha256::digest(source.as_bytes()).into(), match detail {
        None => 0,
        Some(ImageDetail::Auto) => 1,
        Some(ImageDetail::Low) => 2,
        Some(ImageDetail::High) => 3,
        Some(ImageDetail::Original) => 4,
    });
    let mut flights = IMAGE_FLIGHTS.get_or_init(Mutex::default)
        .lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    flights.retain(|_, flight| flight.strong_count() != 0);
    if let Some(existing) = flights.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let flight = Arc::new(Mutex::new(None));
    flights.insert(key, Arc::downgrade(&flight));
    flight
}

fn lookup_prepared_image(
    cache: &PreparedImageCache,
    source: &str,
    fingerprint: u64,
    detail: Option<ImageDetail>,
) -> Option<Arc<PreparedImage>> {
    prepared_image_candidates(cache, fingerprint, detail)
        .into_iter().find(|entry| entry.source.as_ref() == source)
}

pub(super) fn prepare_image(
    image_url: &mut String,
    detail: Option<ImageDetail>,
) -> Result<Option<String>, Arc<ImagePreparationError>> {
    let cache = PREPARED_IMAGES.get_or_init(|| Mutex::new(VecDeque::new()));
    let fingerprint = (image_url.len() <= PROJECTION_CACHE_BYTES).then(|| image_fingerprint(image_url));
    if let Some(fingerprint) = fingerprint
        && let Some(entry) = lookup_prepared_image(cache, image_url, fingerprint, detail)
    {
        *image_url = entry.output.clone();
        return Ok(entry.notice.clone());
    }
    match classify_image_url(image_url) {
        ImageUrlKind::InlineData => {}
        ImageUrlKind::Remote => return Err(Arc::new(ImagePreparationError::RemoteUrlUnsupported)),
        ImageUrlKind::Unsupported => return Err(Arc::new(ImagePreparationError::RepresentationUnsupported)),
    }

    let flight = fingerprint.map(|_| image_flight(image_url, detail));
    let mut shared = flight.as_ref().map(|flight| {
        flight.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    if let Some(fingerprint) = fingerprint {
        // The digest coordinates ownership; exact bytes still decide use.
        let entry = match shared.as_deref().and_then(Option::as_ref) {
            Some(FlightImage::Prepared(entry)) if entry.source.as_ref() == image_url.as_str() =>
                Some(Arc::clone(entry)),
            Some(FlightImage::Failed { source, error }) if source.as_ref() == image_url.as_str() =>
                return Err(Arc::clone(error)),
            _ => lookup_prepared_image(cache, image_url, fingerprint, detail),
        };
        if let Some(entry) = entry {
            *image_url = entry.output.clone();
            return Ok(entry.notice.clone());
        }
    }

    let limits = match detail {
        None | Some(ImageDetail::Auto | ImageDetail::High) => HIGH_DETAIL_LIMITS,
        Some(ImageDetail::Original) => ORIGINAL_DETAIL_LIMITS,
        Some(ImageDetail::Low) => LOW_DETAIL_LIMITS,
    };
    let image = match load_data_url_for_prompt(image_url, PromptImageMode::ResizeWithLimits(limits)) {
        Ok(image) => image,
        Err(error) => {
            let error = Arc::new(ImagePreparationError::from(error));
            if let Some(shared) = shared.as_mut() {
                **shared = Some(FlightImage::Failed {
                    source: image_url.as_str().into(),
                    error: Arc::clone(&error),
                });
            }
            return Err(error);
        }
    };
    let mut notice = String::new();
    if detail == Some(ImageDetail::Original)
        && image.source_dimensions != (image.width, image.height)
    {
        notice = original_detail_resized(image.source_dimensions, (image.width, image.height));
    }
    if image.animation_present {
        if !notice.is_empty() {
            notice.push(' ');
        }
        notice.push_str(ANIMATION_NOT_ANALYZED);
    }
    let output = image.into_data_url();
    let notice = (!notice.is_empty()).then_some(notice);
    let bytes = image_url.len().saturating_add(output.len())
        .saturating_add(notice.as_ref().map_or(0, String::len));
    if let Some(fingerprint) = fingerprint {
        let source = std::mem::replace(image_url, output.clone()).into_boxed_str();
        let prepared = Arc::new(PreparedImage {
            fingerprint,
            source,
            detail,
            output,
            notice: notice.clone(),
            bytes,
        });
        if bytes <= PROJECTION_CACHE_BYTES {
            remember_prepared_image(cache, Arc::clone(&prepared));
        }
        if let Some(shared) = shared.as_mut() {
            **shared = Some(FlightImage::Prepared(prepared));
        }
    } else {
        *image_url = output;
    }
    Ok(notice)
}

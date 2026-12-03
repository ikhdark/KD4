use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageUrlKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::classify_image_url;
use codex_utils_image::ImageProcessingError;
use codex_utils_image::PromptImageMode;
use codex_utils_image::PromptImageResizeLimits;
use codex_utils_image::load_data_url_for_prompt;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use tracing::warn;

// Separate bounded logical-byte budgets for complete immutable projections and
// image fragments reused when a new history tail changes the containing Arc.
const PROJECTION_CACHE_BYTES: usize = 32 * 1024 * 1024;
struct ProjectionEntry {
    source: Arc<[ResponseItem]>,
    formatted: Arc<PromptItemOverrides>,
    overrides: Arc<PromptItemOverrides>,
    supports_original: bool,
    strip_lite: bool,
    bytes: usize,
}
static PROJECTIONS: OnceLock<Mutex<VecDeque<ProjectionEntry>>> = OnceLock::new();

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

pub(crate) const IMAGE_PROCESSING_ERROR_PLACEHOLDER: &str =
    "image content omitted because it could not be processed";
const IMAGE_TOO_LARGE_PLACEHOLDER: &str =
    "image content omitted because it exceeded the supported size limit; use a smaller image";
const REMOTE_IMAGE_URL_PLACEHOLDER: &str =
    "image content omitted because remote image URLs are not supported";
const UNSUPPORTED_IMAGE_URL_PLACEHOLDER: &str =
    "image content omitted because only inline base64 data URLs are supported";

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
enum ImagePreparationError {
    #[error("remote image URLs are not supported")]
    RemoteUrlUnsupported,
    #[error("only inline base64 image data URLs are supported")]
    RepresentationUnsupported,
    #[error(transparent)]
    Processing(#[from] ImageProcessingError),
}

impl ImagePreparationError {
    fn placeholder(&self) -> &'static str {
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

#[derive(Clone, Copy)]
enum MessageImagePolicy {
    BestEffort,
    RequiredIngress,
    DowngradeOriginal,
}

pub fn prepare_response_items(items: &mut [ResponseItem]) {
    let _ = prepare_response_items_with_detail_policy(items, MessageImagePolicy::BestEffort);
}

// Select wire detail after choosing the complete fallback representation.
type PromptItemOverrides = crate::client_common::PromptItemOverrides;

pub fn for_model_image_detail(
    items: Arc<[ResponseItem]>,
    supports_original: bool,
    strip_lite: bool,
) -> std::io::Result<codex_api::ResponsesInput> {
    project_model_image_detail(
        items,
        EMPTY_OVERRIDES.clone(),
        supports_original,
        strip_lite,
        None,
    )
}

static EMPTY_OVERRIDES: std::sync::LazyLock<Arc<PromptItemOverrides>> =
    std::sync::LazyLock::new(Arc::default);

fn cached_image_projection(
    items: &Arc<[ResponseItem]>,
    formatted: &Arc<PromptItemOverrides>,
    supports_original: bool,
    strip_lite: bool,
) -> Option<Arc<PromptItemOverrides>> {
    PROJECTIONS.get()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.matches(items, formatted, supports_original, strip_lite))
        .map(|entry| Arc::clone(&entry.overrides))
}

// A cold conversion (including a wait on another image flight) never occupies
// an async worker. Exact immutable projection hits bypass the executor entirely.
pub(crate) async fn for_model_image_detail_async(
    items: Arc<[ResponseItem]>,
    formatted: Arc<PromptItemOverrides>,
    supports_original: bool,
    strip_lite: bool,
) -> std::io::Result<codex_api::ResponsesInput> {
    if let Some(overrides) = cached_image_projection(&items, &formatted, supports_original, strip_lite) {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(overrides));
    }
    if supports_original || !items.iter().enumerate().any(|(index, item)| {
        image_needs_replacement(formatted.get(&index).map_or(item, Arc::as_ref),
            |detail| detail == Some(ImageDetail::Original))
    }) {
        return project_model_image_detail(items, formatted, supports_original, strip_lite, None);
    }

    static IMAGE_PROJECTION_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = IMAGE_PROJECTION_PERMITS.acquire().await.map_err(std::io::Error::other)?;
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let span = tracing::Span::current();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _span = span.enter();
        project_model_image_detail(items, formatted, supports_original, strip_lite, Some(&cancellation))
    });
    tokio_util::task::AbortOnDropHandle::new(task).await.map_err(std::io::Error::other)?
}

impl ProjectionEntry {
    fn matches(
        &self,
        items: &Arc<[ResponseItem]>,
        formatted: &Arc<PromptItemOverrides>,
        supports_original: bool,
        strip_lite: bool,
    ) -> bool {
        self.supports_original == supports_original
            && self.strip_lite == strip_lite
            && Arc::ptr_eq(&self.source, items)
            && (Arc::ptr_eq(&self.formatted, formatted)
                || (self.formatted.is_empty() && formatted.is_empty()))
    }
}

fn image_needs_replacement(
    item: &ResponseItem,
    needs_replacement: impl Fn(Option<ImageDetail>) -> bool,
) -> bool {
    match item {
        ResponseItem::Message { content, .. } => content.iter().any(|part| {
            matches!(part, ContentItem::InputImage { detail, .. } if needs_replacement(*detail))
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|content| content.iter().any(|part| {
                matches!(part, FunctionCallOutputContentItem::InputImage { detail, .. } if needs_replacement(*detail))
            }))
        }
        _ => false,
    }
}

fn project_model_image_detail(
    items: Arc<[ResponseItem]>,
    formatted: Arc<PromptItemOverrides>,
    supports_original: bool,
    strip_lite: bool,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> std::io::Result<codex_api::ResponsesInput> {
    if supports_original && !strip_lite {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(formatted));
    }
    if let Some(overrides) = cached_image_projection(&items, &formatted, supports_original, strip_lite) {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(overrides));
    }

    let mut overrides = Arc::clone(&formatted);
    let mut replacement_bytes = 0usize;
    let needs_replacement = |detail: Option<ImageDetail>| {
        (!supports_original && detail == Some(ImageDetail::Original))
            || (strip_lite && detail.is_some())
    };
    for (index, original) in items.iter().enumerate() {
        if cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let item = formatted.get(&index).map_or(original, Arc::as_ref);
        if !image_needs_replacement(item, needs_replacement) {
            continue;
        }
        let mut projected = item.clone();
        let slot = std::slice::from_mut(&mut projected);
        if !supports_original {
            prepare_response_items_with_detail_policy(slot, MessageImagePolicy::DowngradeOriginal)?;
        }
        if strip_lite {
            crate::client_common::strip_image_details(slot);
        }
        replacement_bytes = replacement_bytes.saturating_add(
            codex_api::response_event_channel::response_item_payload_bytes(&projected),
        );
        Arc::make_mut(&mut overrides).insert(index, Arc::new(projected));
    }
    if Arc::ptr_eq(&overrides, &formatted) {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(formatted));
    }
    let formatted_bytes = formatted.values().fold(0usize, |bytes, item| {
        bytes.saturating_add(codex_api::response_event_channel::response_item_payload_bytes(item))
    });
    let bytes = projection_bytes(&items).saturating_add(formatted_bytes).saturating_add(replacement_bytes);
    if bytes <= PROJECTION_CACHE_BYTES {
        let cache = PROJECTIONS.get_or_init(|| Mutex::new(VecDeque::new()));
        let mut evicted = Vec::new();
        let mut entries = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = entries.iter().find(|entry| {
            entry.matches(&items, &formatted, supports_original, strip_lite)
        }) {
            let duplicate = std::mem::replace(&mut overrides, Arc::clone(&existing.overrides));
            drop(entries);
            drop(duplicate);
        } else {
            while entries.iter().map(|entry| entry.bytes).sum::<usize>().saturating_add(bytes)
                > PROJECTION_CACHE_BYTES || entries.len() >= 32
            {
                if let Some(entry) = entries.pop_front() {
                    evicted.push(entry);
                }
            }
            entries.push_back(ProjectionEntry {
                source: Arc::clone(&items),
                formatted,
                overrides: Arc::clone(&overrides),
                supports_original,
                strip_lite,
                bytes,
            });
            drop(entries);
        }
    }
    Ok(codex_api::ResponsesInput::from(items).with_history_overrides(overrides))
}

fn projection_bytes(items: &[ResponseItem]) -> usize {
    items.iter().fold(std::mem::size_of_val(items), |bytes, item| {
        bytes.saturating_add(codex_api::response_event_channel::response_item_payload_bytes(item))
    })
}

fn prepare_response_items_with_detail_policy(
    items: &mut [ResponseItem],
    policy: MessageImagePolicy,
) -> std::io::Result<()> {
    for item in items {
        match item {
            ResponseItem::Message { content, .. } => {
                try_prepare_message_content(content, policy)?;
            }
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                if let Some(content) = output.content_items_mut() {
                    prepare_tool_output_content(
                        content,
                        !matches!(policy, MessageImagePolicy::DowngradeOriginal),
                    );
                }
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => {}
        }
    }
    Ok(())
}

pub fn response_items_need_preparation(items: &[ResponseItem]) -> bool {
    items.iter().any(|item| match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .any(|item| matches!(item, ContentItem::InputImage { .. })),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().is_some_and(|content| {
                content
                    .iter()
                    .any(|item| matches!(item, FunctionCallOutputContentItem::InputImage { .. }))
            })
        }
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::ContextCompaction { .. }
        | ResponseItem::Other => false,
    })
}

pub fn prepare_required_user_images(item: &mut ResponseItem) -> std::io::Result<()> {
    if let ResponseItem::Message { content, .. } = item {
        try_prepare_message_content(content, MessageImagePolicy::RequiredIngress)?;
    }
    Ok(())
}

pub fn image_input_count(items: &[ResponseItem]) -> usize {
    items.iter().map(|item| match item {
        ResponseItem::Message { content, .. } => content.iter()
            .filter(|part| matches!(part, ContentItem::InputImage { .. })).count(),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => output.content_items()
            .map_or(0, |content| content.iter().filter(|part|
                matches!(part, FunctionCallOutputContentItem::InputImage { .. })).count()),
        ResponseItem::ImageGenerationCall { result, .. } => usize::from(result.as_ref().is_some_and(|image| !image.is_empty())),
        _ => 0,
    }).sum()
}

fn try_prepare_message_content(
    items: &mut Vec<ContentItem>,
    policy: MessageImagePolicy,
) -> std::io::Result<()> {
    let downgraded = matches!(policy, MessageImagePolicy::DowngradeOriginal);
    let required_at_ingress = matches!(policy, MessageImagePolicy::RequiredIngress);
    let mut image_index = 0;
    let mut notices = Vec::new();
    for index in 0..items.len() {
        if let ContentItem::InputImage {
            image_url,
            detail,
            required,
        } = &mut items[index]
        {
            image_index += 1;
            if downgraded && *detail != Some(ImageDetail::Original) {
                continue;
            }
            let projected_detail = if downgraded {
                Some(ImageDetail::High)
            } else {
                *detail
            };
            match prepare_image(image_url, projected_detail) {
                Ok(notice) => {
                    *detail = projected_detail;
                    *required |= required_at_ingress;
                    if let Some(text) = detail_notice(notice, downgraded) {
                        let notice_index = if matches!(items.get(index + 1), Some(ContentItem::InputText { text }) if codex_protocol::models::is_image_close_tag_text(text))
                        {
                            index + 2
                        } else {
                            index + 1
                        };
                        if !matches!(items.get(notice_index), Some(ContentItem::InputText { text: existing }) if existing == &text)
                        {
                            notices.push((notice_index, ContentItem::InputText { text }));
                        }
                    }
                }
                Err(error) => {
                    if required_at_ingress || (downgraded && *required) {
                        insert_notices(items, notices);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("Required image attachment {image_index} could not be delivered: {error}"),
                        ));
                    }
                    if *required {
                        // Live ingress already prepared these bytes. A failed
                        // best-effort reprocessing pass must not erase them.
                        warn!(target: "codex_core::image_preparation", %error, "retaining previously prepared required message image");
                        continue;
                    }
                    warn!(target: "codex_core::image_preparation", %error, "failed to prepare message image");
                    items[index] = ContentItem::InputText {
                        text: error.placeholder().to_string(),
                    };
                }
            }
        }
    }
    insert_notices(items, notices);
    Ok(())
}

fn prepare_tool_output_content(
    items: &mut Vec<FunctionCallOutputContentItem>,
    supports_original: bool,
) {
    let mut notices = Vec::new();
    for index in 0..items.len() {
        if let FunctionCallOutputContentItem::InputImage { image_url, detail } = &mut items[index] {
            if !supports_original && *detail != Some(ImageDetail::Original) {
                continue;
            }
            let downgraded = !supports_original;
            if downgraded {
                *detail = Some(ImageDetail::High);
            }
            match prepare_image(image_url, *detail).map(|notice| detail_notice(notice, downgraded))
            {
                Ok(Some(text)) => {
                    if !matches!(items.get(index + 1), Some(FunctionCallOutputContentItem::InputText { text: existing }) if existing == &text)
                    {
                        notices.push((index + 1, FunctionCallOutputContentItem::InputText { text }));
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    warn!(target: "codex_core::image_preparation", %error, "failed to prepare tool output image");
                    items[index] = FunctionCallOutputContentItem::InputText {
                        text: error.placeholder().to_string(),
                    };
                }
            }
        }
    }
    insert_notices(items, notices);
}

fn insert_notices<T>(items: &mut Vec<T>, mut notices: Vec<(usize, T)>) {
    // The common no-notice path retains the original allocation. Multiple
    // notices use original positions in ascending order and move each item once.
    match notices.len() {
        0 => return,
        1 => {
            if let Some((index, notice)) = notices.pop() {
                items.insert(index, notice);
            }
            return;
        }
        _ => {}
    }
    let capacity = items.len() + notices.len();
    let mut original = std::mem::replace(items, Vec::with_capacity(capacity)).into_iter();
    let mut offset = 0;
    for (index, notice) in notices {
        items.extend(original.by_ref().take(index - offset));
        items.push(notice);
        offset = index;
    }
    items.extend(original);
}

fn detail_notice(notice: Option<String>, downgraded: bool) -> Option<String> {
    let notice = if !downgraded {
        notice
    } else {
        Some(format!(
            "Original image detail is unavailable for this model; high-detail resolution limits apply.{}",
            notice.map_or_else(String::new, |notice| format!(" {notice}")),
        ))
    };
    notice.map(|notice| format!("<image_preparation_notice>{notice}</image_preparation_notice>"))
}

pub fn is_image_preparation_notice(text: &str) -> bool {
    text.starts_with("<image_preparation_notice>") && text.ends_with("</image_preparation_notice>")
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

fn prepare_image(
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
        notice = format!(
            "Original-detail image resized from {}x{} to {}x{} to satisfy image safety limits; exact source resolution was not delivered.",
            image.source_dimensions.0, image.source_dimensions.1, image.width, image.height,
        );
    }
    if image.animation_present {
        if !notice.is_empty() {
            notice.push(' ');
        }
        notice.push_str("This image contains animation. Only a static first/default image is inspected; other animation frames have not been analyzed.");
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

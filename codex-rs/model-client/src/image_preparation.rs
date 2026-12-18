mod inline_image;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ResponseItem;
use tracing::warn;

use inline_image::prepare_image;

// Separate bounded logical-byte budgets for complete immutable projections and
// image fragments reused when a new history tail changes the containing Arc.
const PROJECTION_CACHE_BYTES: usize = 32 * 1024 * 1024;
struct ProjectionEntry {
    source: Arc<[ResponseItem]>,
    formatted: Arc<PromptItemOverrides>,
    overrides: Arc<PromptItemOverrides>,
    supports_original: bool,
    bytes: usize,
}
static PROJECTIONS: OnceLock<Mutex<VecDeque<ProjectionEntry>>> = OnceLock::new();

pub(crate) const IMAGE_PROCESSING_ERROR_PLACEHOLDER: &str =
    "image content omitted because it could not be processed";

#[derive(Clone, Copy)]
enum MessageImagePolicy {
    BestEffort,
    RequiredIngress,
    DowngradeOriginal,
}

pub fn prepare_response_items(items: &mut [ResponseItem]) {
    let _ = prepare_response_items_with_detail_policy(items, MessageImagePolicy::BestEffort);
}

// Cold preparation decodes, resizes and encodes on the calling thread. Async
// owners hand the batch to these bounded blocking slots instead. Live required
// ingress and best-effort history reconstruction are bounded separately, so a
// long resume cannot hold a new user message behind it, and neither shares the
// request projection's slots.
static IMAGE_INGRESS_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
static IMAGE_HISTORY_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

#[derive(Clone, Copy)]
enum IngressPass {
    /// [`prepare_required_user_images`] on each message, or only on user ones.
    Required { user_only: bool },
    /// [`prepare_response_items`].
    BestEffort,
}

impl IngressPass {
    fn has_work(self, items: &[ResponseItem]) -> bool {
        match self {
            IngressPass::Required { user_only } => items.iter().any(|item| {
                matches!(item, ResponseItem::Message { role, content, .. }
                    if (!user_only || role == "user")
                        && content.iter().any(|part| matches!(part, ContentItem::InputImage { .. })))
            }),
            IngressPass::BestEffort => response_items_need_preparation(items),
        }
    }

    fn run(
        self,
        items: &mut [ResponseItem],
        cancellation: Option<&tokio_util::sync::CancellationToken>,
    ) -> std::io::Result<()> {
        match self {
            IngressPass::Required { user_only } => {
                for item in items {
                    if let ResponseItem::Message { role, content, .. } = item
                        && (!user_only || role == "user")
                    {
                        try_prepare_message_content(
                            content,
                            MessageImagePolicy::RequiredIngress,
                            cancellation,
                        )?;
                    }
                }
                Ok(())
            }
            IngressPass::BestEffort => prepare_response_items_until_cancelled(
                items,
                MessageImagePolicy::BestEffort,
                cancellation,
            ),
        }
    }
}

/// [`prepare_required_user_images`] for an async owner: the same required
/// ingress contract, with a cold conversion kept off the async runtime.
pub async fn prepare_required_user_images_async(item: ResponseItem) -> std::io::Result<ResponseItem> {
    let pass = IngressPass::Required { user_only: false };
    let (mut items, prepared) = prepare_off_runtime(&IMAGE_INGRESS_PERMITS, vec![item], pass).await;
    prepared?;
    items
        .pop()
        .ok_or_else(|| std::io::Error::other("image preparation lost its item"))
}

/// Required ingress for a newly supplied batch: every user message is prepared
/// before the batch is returned, and the first failure rejects all of it.
pub async fn prepare_required_user_message_images_async(
    items: Vec<ResponseItem>,
) -> std::io::Result<Vec<ResponseItem>> {
    let pass = IngressPass::Required { user_only: true };
    let (items, prepared) = prepare_off_runtime(&IMAGE_INGRESS_PERMITS, items, pass).await;
    prepared.map(|()| items)
}

/// [`prepare_response_items`] for an async owner.
pub async fn prepare_response_items_async(items: Vec<ResponseItem>) -> Vec<ResponseItem> {
    prepare_off_runtime(&IMAGE_HISTORY_PERMITS, items, IngressPass::BestEffort)
        .await
        .0
}

// A batch without images never reaches the executor. Dropping the returned
// future stops the pass at its next image; the abandoned batch is discarded
// with it, so nothing partial is published.
async fn prepare_off_runtime(
    permits: &'static tokio::sync::Semaphore,
    mut items: Vec<ResponseItem>,
    pass: IngressPass,
) -> (Vec<ResponseItem>, std::io::Result<()>) {
    if !pass.has_work(&items) {
        return (items, Ok(()));
    }
    let Ok(permit) = permits.acquire().await else {
        let prepared = pass.run(&mut items, None);
        return (items, prepared);
    };
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let span = tracing::Span::current();
    // The batch stays reachable from here, so a job that never starts cannot
    // lose it.
    let batch = Arc::new(Mutex::new(items));
    let job_batch = Arc::clone(&batch);
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _span = span.enter();
        let mut items = job_batch.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        pass.run(&mut items, Some(&cancellation))
    });
    let prepared = match tokio_util::task::AbortOnDropHandle::new(task).await {
        Ok(prepared) => Some(prepared),
        Err(error) => match error.try_into_panic() {
            // As when the pass ran on this task, its panic belongs to the owner.
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => None,
        },
    };
    let mut items =
        std::mem::take(&mut *batch.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    // The job never started, so the batch is untouched: run the pass here.
    let prepared = prepared.unwrap_or_else(|| pass.run(&mut items, None));
    (items, prepared)
}

// Select wire detail after choosing the complete fallback representation.
type PromptItemOverrides = crate::client_common::PromptItemOverrides;

pub fn for_model_image_detail(
    items: Arc<[ResponseItem]>,
    supports_original: bool,
) -> std::io::Result<codex_api::ResponsesInput> {
    project_model_image_detail(
        items,
        EMPTY_OVERRIDES.clone(),
        supports_original,
        None,
    )
}

static EMPTY_OVERRIDES: std::sync::LazyLock<Arc<PromptItemOverrides>> =
    std::sync::LazyLock::new(Arc::default);

fn cached_image_projection(
    items: &Arc<[ResponseItem]>,
    formatted: &Arc<PromptItemOverrides>,
    supports_original: bool,
) -> Option<Arc<PromptItemOverrides>> {
    PROJECTIONS.get()?.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.matches(items, formatted, supports_original))
        .map(|entry| Arc::clone(&entry.overrides))
}

// A cold conversion (including a wait on another image flight) never occupies
// an async worker. Exact immutable projection hits bypass the executor entirely.
pub(crate) async fn for_model_image_detail_async(
    items: Arc<[ResponseItem]>,
    formatted: Arc<PromptItemOverrides>,
    supports_original: bool,
) -> std::io::Result<codex_api::ResponsesInput> {
    if let Some(overrides) = cached_image_projection(&items, &formatted, supports_original) {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(overrides));
    }
    if supports_original || !items.iter().enumerate().any(|(index, item)| {
        image_needs_replacement(formatted.get(&index).map_or(item, Arc::as_ref),
            |detail| detail == Some(ImageDetail::Original))
    }) {
        return project_model_image_detail(items, formatted, supports_original, None);
    }

    static IMAGE_PROJECTION_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let permit = IMAGE_PROJECTION_PERMITS.acquire().await.map_err(std::io::Error::other)?;
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let span = tracing::Span::current();
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let _span = span.enter();
        project_model_image_detail(items, formatted, supports_original, Some(&cancellation))
    });
    tokio_util::task::AbortOnDropHandle::new(task).await.map_err(std::io::Error::other)?
}

impl ProjectionEntry {
    fn matches(
        &self,
        items: &Arc<[ResponseItem]>,
        formatted: &Arc<PromptItemOverrides>,
        supports_original: bool,
    ) -> bool {
        self.supports_original == supports_original
            && Arc::ptr_eq(&self.source, items)
            && (Arc::ptr_eq(&self.formatted, formatted)
                || (self.formatted.is_empty() && formatted.is_empty()))
    }
}

pub(crate) fn has_image_details(item: &ResponseItem) -> bool {
    image_needs_replacement(item, |detail| detail.is_some())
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
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> std::io::Result<codex_api::ResponsesInput> {
    if let Some(overrides) = cached_image_projection(&items, &formatted, supports_original) {
        return Ok(codex_api::ResponsesInput::from(items).with_history_overrides(overrides));
    }

    let mut overrides = Arc::clone(&formatted);
    let mut replacement_bytes = 0usize;
    for (index, original) in items.iter().enumerate() {
        if cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        let item = formatted.get(&index).map_or(original, Arc::as_ref);
        if !has_image_details(item) {
            continue;
        }
        let mut projected = item.clone();
        let slot = std::slice::from_mut(&mut projected);
        if !supports_original {
            prepare_response_items_with_detail_policy(slot, MessageImagePolicy::DowngradeOriginal)?;
        }
        crate::client_common::strip_image_details(slot);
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
            entry.matches(&items, &formatted, supports_original)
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
    prepare_response_items_until_cancelled(items, policy, None)
}

fn prepare_response_items_until_cancelled(
    items: &mut [ResponseItem],
    policy: MessageImagePolicy,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> std::io::Result<()> {
    for item in items {
        if cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        match item {
            ResponseItem::Message { content, .. } => {
                try_prepare_message_content(content, policy, cancellation)?;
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
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ConfigurationUpdate { .. }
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
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::Other => false,
    })
}

pub fn prepare_required_user_images(item: &mut ResponseItem) -> std::io::Result<()> {
    if let ResponseItem::Message { content, .. } = item {
        try_prepare_message_content(content, MessageImagePolicy::RequiredIngress, None)?;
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
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> std::io::Result<()> {
    let downgraded = matches!(policy, MessageImagePolicy::DowngradeOriginal);
    let required_at_ingress = matches!(policy, MessageImagePolicy::RequiredIngress);
    let mut image_index = 0;
    let mut notices = Vec::new();
    for index in 0..items.len() {
        if matches!(items[index], ContentItem::InputImage { .. })
            && cancellation.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            insert_notices(items, notices);
            return Err(std::io::ErrorKind::Interrupted.into());
        }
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

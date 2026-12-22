mod request;

use std::future::Future;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_conversation::context::extension_image_generation_output_hint;
use codex_tool_artifacts::image_generation_artifact_path;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ConversationHistoryRequirement;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_api::TurnItemEmitter;
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_extension_items::image_generation::ImageGenerationStatus;
use codex_extension_items::image_generation::ImageGenerationUsage;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolExposure;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_path_uri::PathUri;
use serde_json::Map;
use serde_json::Value;

use self::request::ImageRequest;
use self::request::image_history_requirement;
use self::request::imagegen_tool_spec;
use self::request::parse_args;
use self::request::request_for_call_args;
use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;
use crate::backend::CodexImagesBackend;

const IMAGE_MODEL: &str = "gpt-image-2";
const REFERENCE_PREPARATION_TIMEOUT: Duration = Duration::from_secs(60);
const IMAGE_EVENT_TIMEOUT: Duration = Duration::from_secs(15);
const IMAGE_OPERATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const IMAGE_VALIDATION_TIMEOUT: Duration = Duration::from_secs(30);
const IMAGE_SAVE_TIMEOUT: Duration = Duration::from_secs(30);
const DROPPED_IMAGE_COMPLETION_GRACE: Duration = Duration::from_secs(
    IMAGE_VALIDATION_TIMEOUT.as_secs() + IMAGE_SAVE_TIMEOUT.as_secs()
        + IMAGE_EVENT_TIMEOUT.as_secs() + 1,
);
static IMAGE_PROCESSING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

async fn process_image<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let Ok(permit) = IMAGE_PROCESSING.acquire().await else {
        unreachable!("global image processing semaphore is never closed");
    };
    // A timed-out caller can drop the join handle, not the work's capacity.
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    }).await
}

#[derive(Clone)]
pub(crate) struct ImageGenerationTool {
    backend: CodexImagesBackend,
    save_root: Option<AbsolutePathBuf>,
    thread_id: String,
}

impl ImageGenerationTool {
    /// Creates an image-generation tool backed by an image API executor.
    pub(crate) fn new(
        backend: CodexImagesBackend,
        save_root: Option<AbsolutePathBuf>,
        thread_id: String,
    ) -> Self {
        Self {
            backend,
            save_root,
            thread_id,
        }
    }
}

struct ImageCompletion<F: Future + Send + 'static> {
    call_id: String,
    pending: Option<Pin<Box<F>>>,
    drop_notice: Option<tokio::sync::oneshot::Sender<()>>,
}

impl<F: Future + Send + 'static> Drop for ImageCompletion<F> {
    fn drop(&mut self) {
        let Some(mut completion) = self.pending.take() else {
            return;
        };
        // A future that panicked cannot be resumed.
        if std::thread::panicking() {
            return;
        }

        // Core can abort dispatch while local processing or publication is
        // pending. Keep the same future: a save may already be in progress or
        // the emitter may already have written the canonical item.
        if let Some(drop_notice) = self.drop_notice.take() {
            let _ = drop_notice.send(());
        }
        let call_id = std::mem::take(&mut self.call_id);
        let deadline = tokio::time::Instant::now() + DROPPED_IMAGE_COMPLETION_GRACE;
        tokio::spawn(async move {
            // Timeout polls its inner future first. Do not start another phase
            // on a poll after the deadline (including a delayed first poll).
            let completion = poll_fn(|cx| {
                if tokio::time::Instant::now() >= deadline {
                    return Poll::Pending;
                }
                completion.as_mut().poll(cx)
            });
            if tokio::time::timeout_at(deadline, completion).await.is_err() {
                tracing::warn!(%call_id, "image completion did not settle after dispatch was dropped");
            }
        });
    }
}

/// Only local continuation work enters this guard; it never owns a provider request.
async fn run_image_completion<T: Send + 'static>(
    call_id: String,
    cancellation: Option<impl Future<Output = ()>>,
    drop_notice: Option<tokio::sync::oneshot::Sender<()>>,
    completion: impl Future<Output = Result<T, FunctionCallError>> + Send + 'static,
) -> Result<T, FunctionCallError> {
    let mut completion = ImageCompletion {
        call_id,
        pending: Some(Box::pin(completion)),
        drop_notice,
    };
    let pending = completion
        .pending
        .as_mut()
        .unwrap_or_else(|| unreachable!("image completion future is pending"));
    let result = if let Some(cancellation) = cancellation {
        tokio::select! {
            biased;
            result = pending => result,
            () = cancellation => {
                // Keep the exact pending save/publication; the Drop guard takes over.
                return Err(FunctionCallError::RespondToModel(
                    "Stopped waiting after the image provider responded. Local image delivery may still finish; do not regenerate automatically.".into(),
                ));
            }
        }
    } else {
        pending.await
    };
    completion.pending = None;
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImagePhase {
    PrepareReferences,
    PublishStart,
    SettleStart,
    Provider,
    Validate,
    Save,
    PublishTerminal,
}

impl ImagePhase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::PrepareReferences => "prepare_references",
            Self::PublishStart => "publish_start",
            Self::SettleStart => "settle_start",
            Self::Provider => "provider",
            Self::Validate => "validate",
            Self::Save => "save",
            Self::PublishTerminal => "publish_terminal",
        }
    }
}

async fn bounded_image_phase<T>(
    phase: ImagePhase,
    budget: Duration,
    work: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    let start = tokio::time::Instant::now();
    let result = tokio::time::timeout(budget, work).await;
    tracing::debug!(
        phase = phase.as_str(),
        elapsed_ms = start.elapsed().as_millis() as u64,
        timed_out = result.is_err(),
        "image tool phase settled"
    );
    result
}

async fn publish_image_completion(
    emitter: &dyn TurnItemEmitter,
    item: ImageGenerationItem,
) -> bool {
    let call_id = item.id.clone();
    let published = bounded_image_phase(
        ImagePhase::PublishTerminal,
        IMAGE_EVENT_TIMEOUT,
        emitter.emit_completed(ExtensionItem::ImageGeneration(item)),
    )
    .await
    .is_ok();
    if !published {
        tracing::warn!(%call_id, "image terminal publication did not settle before its deadline");
    }
    published
}

impl ToolExecutor<ToolCall> for ImageGenerationTool {
    /// Keeps the tool in the existing image-generation Responses namespace.
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(IMAGE_GEN_NAMESPACE, IMAGEGEN_TOOL_NAME)
    }

    /// Advertises the model contract: a rewritten prompt and optional edit references.
    fn spec(&self) -> ToolSpec {
        imagegen_tool_spec()
    }

    /// Exposes image generation directly and through the nested code-mode tool surface.
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn conversation_history_requirement(
        &self,
        payload: &ToolPayload,
    ) -> ConversationHistoryRequirement {
        image_history_requirement(payload)
    }

    fn handles_runtime_cancellation(&self) -> bool {
        true
    }

    /// Executes the selected image operation and returns the completed image result.
    fn handle(&self, call: ToolCall) -> codex_extension_api::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(call))
    }
}

impl ImageGenerationTool {
    #[tracing::instrument(skip_all, fields(call_id = %call.call_id))]
    async fn handle_call(&self, call: ToolCall) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        let args = parse_args(&call)?;
        let Some(request) = call
            .cancellation_token
            .run_until_cancelled(bounded_image_phase(
                ImagePhase::PrepareReferences,
                REFERENCE_PREPARATION_TIMEOUT,
                request_for_call_args(
                    &args,
                    call.conversation_history.items(),
                    &call.local_environment,
                ),
            ))
            .await
        else {
            return Err(ImageFailure::CANCELLED_BEFORE_REQUEST.model_error());
        };
        let request = request.map_err(|_| FunctionCallError::RespondToModel(
            "Image reference preparation timed out after 60 seconds; no provider request was sent.".into(),
        ))??;
        if call.cancellation_token.is_cancelled() {
            return Err(ImageFailure::CANCELLED_BEFORE_REQUEST.model_error());
        }
        let emitter = Arc::clone(&call.turn_item_emitter);
        let call_id = call.call_id.clone();
        let prompt = args.prompt.clone();
        let cancelled = call.cancellation_token.clone();
        let (drop_notice, mut dropped) = tokio::sync::oneshot::channel();
        run_image_completion(
            call_id.clone(),
            None::<std::future::Ready<()>>,
            Some(drop_notice),
            async move {
                let mut start = emitter.emit_started(ExtensionItem::ImageGeneration(
                    ImageGenerationItem {
                        id: call_id.clone(),
                        status: ImageGenerationStatus::InProgress.as_str().to_owned(),
                        revised_prompt: None,
                        result: None,
                        error: None,
                        saved_path: None,
                        provider_usage: None,
                    },
                ));
                let mut polled = false;
                let attempted = tokio::select! {
                    biased;
                    _ = &mut dropped => None,
                    () = cancelled.cancelled() => None,
                    result = bounded_image_phase(ImagePhase::PublishStart, IMAGE_EVENT_TIMEOUT, poll_fn(|cx| {
                        polled = true;
                        start.as_mut().poll(cx)
                    })) => Some(result),
                };
                let failure = match attempted {
                    Some(Ok(())) => return Ok(()),
                    Some(Err(_)) => ImageFailure::START_TIMEOUT,
                    None => ImageFailure::CANCELLED_BEFORE_REQUEST,
                };
                if polled {
                    if bounded_image_phase(ImagePhase::SettleStart, IMAGE_EVENT_TIMEOUT, start).await.is_ok() {
                        emit_failed_result(&call_id, emitter.as_ref(), &prompt, None, failure).await;
                    } else {
                        tracing::warn!(%call_id, "image start publication is unconfirmed; no provider request was sent");
                    }
                }
                Err(failure.model_error())
            },
        ).await?;
        let operation_result = {
            let operation = async {
                match request {
                    ImageRequest::Generate(request) => self.backend.generate(request).await,
                    ImageRequest::Edit(request) => self.backend.edit(request).await,
                }
            };
            // Provider setup, headers and complete body collection share this
            // deadline. Local cancellation cannot confirm remote cancellation.
            match call
                .cancellation_token
                .run_until_cancelled(bounded_image_phase(
                    ImagePhase::Provider,
                    IMAGE_OPERATION_TIMEOUT,
                    operation,
                ))
                .await
            {
                None => Err(ImageFailure::WAIT_CANCELLED),
                Some(Err(_)) => Err(ImageFailure::PROVIDER_TIMEOUT),
                Some(Ok(Err(_error))) => Err(ImageFailure::PROVIDER_ERROR),
                Some(Ok(Ok(result))) => Ok(result),
            }
        };
        let ToolCall {
            call_id,
            turn_item_emitter,
            cancellation_token,
            ..
        } = call;
        let save_root = self.save_root.clone();
        let thread_id = self.thread_id.clone();

        // If there is a provider response, cancellation hands off the same
        // local continuation. For failures, preserve the specific error for the
        // caller and give the failed item only its bounded publication window.
        let cancellation = operation_result
            .is_ok()
            .then(|| cancellation_token.cancelled());
        run_image_completion(call_id.clone(), cancellation, None, async move {
            let emitter = turn_item_emitter.as_ref();
            let response = match operation_result {
                Ok(result) => result,
                Err(failure) => {
                    emit_failed_result(&call_id, emitter, &args.prompt, None, failure).await;
                    return Err(failure.model_error());
                }
            };
            let receipt = response.usage;
            let status = receipt.status();
            let mut usage = receipt.counts.unwrap_or_default();
            let input_details = usage.input_tokens_details.as_ref();
            let output_details = usage.output_tokens_details.as_ref();
            // This response receipt is separate from HTTP attempt telemetry and
            // includes usage even when no usable image can be delivered.
            tracing::info!(
                event.name = "codex.image_api_usage",
                %call_id,
                model = IMAGE_MODEL,
                usage_status = status,
                malformed_fields = ?receipt.malformed_fields,
                inconsistent_totals = receipt.inconsistent_totals,
                input_tokens = usage.input_tokens,
                output_tokens = usage.output_tokens,
                total_tokens = usage.total_tokens,
                input_image_tokens = input_details.and_then(|details| details.image_tokens),
                input_text_tokens = input_details.and_then(|details| details.text_tokens),
                output_image_tokens = output_details.and_then(|details| details.image_tokens),
                output_text_tokens = output_details.and_then(|details| details.text_tokens),
                "standalone image provider usage receipt"
            );
            usage.model = Some(IMAGE_MODEL.to_string());
            let Some(data) = response.data.into_iter().next() else {
                let failure = ImageFailure::NO_IMAGE_DATA;
                emit_failed_result(&call_id, emitter, &args.prompt, Some(usage), failure).await;
                return Err(failure.model_error());
            };
            complete_image_generation(
                &call_id,
                emitter,
                args.prompt,
                data.b64_json,
                save_root.as_ref(),
                &thread_id,
                Some(usage),
            )
            .await
        })
        .await
    }
}

async fn complete_image_generation(
    call_id: &str,
    emitter: &dyn TurnItemEmitter,
    prompt: String,
    result: String,
    save_root: Option<&AbsolutePathBuf>,
    thread_id: &str,
    provider_usage: Option<ImageGenerationUsage>,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let validation = bounded_image_phase(ImagePhase::Validate, IMAGE_VALIDATION_TIMEOUT, async {
        let retain_bytes = save_root.is_some();
        process_image(move || validate_generated_image(result, retain_bytes))
            .await
            .map_err(|error| {
                (
                    ImageFailure::VALIDATION_ERROR,
                    format!("image validation failed: {error}"),
                )
            })
            .and_then(|result| result)
    })
    .await;
    let (result, bytes) = match validation {
        Ok(Ok(image)) => image,
        Ok(Err((failure, message))) => {
            emit_failed_result(call_id, emitter, &prompt, provider_usage, failure).await;
            return Err(FunctionCallError::RespondToModel(message));
        }
        Err(_) => {
            let failure = ImageFailure::VALIDATION_TIMEOUT;
            emit_failed_result(call_id, emitter, &prompt, provider_usage, failure).await;
            return Err(failure.model_error());
        }
    };
    let result = Arc::new(result);
    // After validation, preserve the returned bytes even if saving fails.
    // Only report a saved path after the write has returned successfully.
    let (saved_path, delivery_hint) =
        persist_generated_image(LOCAL_FS.as_ref(), save_root, thread_id, call_id, bytes).await;
    let item = ImageGenerationItem {
        id: call_id.to_string(),
        status: ImageGenerationStatus::Completed.as_str().to_owned(),
        revised_prompt: Some(prompt),
        result: Some(Arc::clone(&result)),
        error: None,
        saved_path: saved_path.clone(),
        provider_usage,
    };
    let published = publish_image_completion(emitter, item).await;
    let saved_hint = saved_path.as_ref().and_then(|output_path| {
        let output_dir = output_path.parent()?;
        extension_image_generation_output_hint(output_dir.display(), output_path.display())
    });
    let mut output_hint = delivery_hint.to_string();
    if let Some(hint) = saved_hint {
        output_hint.push('\n');
        output_hint.push_str(&hint);
    }
    if !published {
        output_hint.push_str("\nThe image is returned here, but its separate completion notification did not settle before the deadline. Do not regenerate automatically.");
    }
    Ok(Box::new(GeneratedImageOutput {
        result,
        output_hint: Some(output_hint),
    }))
}

/// Validate provider bytes even when persistence is disabled or fails.
fn validate_generated_image(
    mut result: String,
    retain_save_bytes: bool,
) -> Result<(String, Vec<u8>), (ImageFailure, String)> {
    // Most provider results are already trimmed. Keep their original allocation.
    result.truncate(result.trim_end().len());
    let leading = result.len() - result.trim_start().len();
    if leading != 0 {
        drop(result.drain(..leading));
    }
    if result.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES.div_ceil(3) * 4 {
        return Err((
            ImageFailure::IMAGE_TOO_LARGE,
            ImageFailure::IMAGE_TOO_LARGE.message.to_string(),
        ));
    }
    let bytes = BASE64_STANDARD.decode(&result).map_err(|error| {
        (
            ImageFailure::INVALID_BASE64,
            format!("generated image contains invalid base64: {error}"),
        )
    })?;
    if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
        return Err((
            ImageFailure::IMAGE_TOO_LARGE,
            ImageFailure::IMAGE_TOO_LARGE.message.to_string(),
        ));
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err((
            ImageFailure::NOT_PNG,
            ImageFailure::NOT_PNG.message.to_string(),
        ));
    }
    let image = load_for_prompt_bytes(
        std::path::Path::new("generated.png"),
        bytes,
        PromptImageMode::Original,
    )
    .map_err(|error| {
        (
            ImageFailure::INVALID_PNG,
            format!("generated image is not a valid PNG: {error}"),
        )
    })?;
    let bytes = if retain_save_bytes { image.bytes.to_vec() } else { Vec::new() };
    Ok((result, bytes))
}

/// Only fixed, bounded diagnostics cross into persisted/client-visible events.
#[derive(Clone, Copy)]
struct ImageFailure {
    code: &'static str,
    message: &'static str,
    provider_completion_unknown: bool,
}

// Keep the persisted uncertainty flag and both client/model notices in sync.
macro_rules! uncertain_provider_failure {
    ($code:literal, $reason:literal) => {
        uncertain_provider_failure!($code, $reason, "No replacement request was submitted automatically.")
    };
    ($code:literal, $reason:literal, $recovery:literal) => {
        ImageFailure::new(
            $code,
            concat!($reason, "; provider completion is unknown if the request was dispatched. ", $recovery),
            true,
        )
    };
}

impl ImageFailure {
    const fn new(
        code: &'static str,
        message: &'static str,
        provider_completion_unknown: bool,
    ) -> Self {
        Self {
            code,
            message,
            provider_completion_unknown,
        }
    }

    const CANCELLED_BEFORE_REQUEST: Self = Self::new(
        "cancelled_before_provider",
        "Image generation cancelled before starting the provider request.",
        false,
    );
    const START_TIMEOUT: Self = Self::new(
        "start_publication_timeout",
        "Image start publication timed out; no provider request was sent.",
        false,
    );
    const WAIT_CANCELLED: Self = uncertain_provider_failure!(
        "provider_wait_cancelled",
        "Image generation stopped waiting locally"
    );
    const PROVIDER_TIMEOUT: Self = uncertain_provider_failure!(
        "provider_timeout",
        "Image generation timed out after 15 minutes"
    );
    // Transport and body failures do not prove the provider stopped.
    const PROVIDER_ERROR: Self = uncertain_provider_failure!(
        "provider_error",
        "The image provider operation failed locally",
        "Do not regenerate automatically."
    );
    const NO_IMAGE_DATA: Self = Self::new(
        "empty_provider_result",
        "Image generation returned no image data.",
        false,
    );
    const IMAGE_TOO_LARGE: Self = Self::new(
        "provider_image_too_large",
        "Generated image exceeds the image byte limit.",
        false,
    );
    const INVALID_BASE64: Self = Self::new(
        "invalid_provider_base64",
        "Generated image contains invalid base64.",
        false,
    );
    const NOT_PNG: Self = Self::new(
        "provider_image_not_png",
        "Generated image is not a PNG image.",
        false,
    );
    const INVALID_PNG: Self = Self::new(
        "invalid_provider_png",
        "Generated image is not a valid PNG.",
        false,
    );
    const VALIDATION_ERROR: Self = Self::new(
        "image_validation_error",
        "Local image validation could not finish.",
        false,
    );
    const VALIDATION_TIMEOUT: Self = Self::new(
        "image_validation_timeout",
        "The provider returned an image, but local validation did not settle after 30 seconds.",
        false,
    );

    fn model_error(self) -> FunctionCallError {
        FunctionCallError::RespondToModel(self.message.to_string())
    }

    fn event_error(self) -> Value {
        serde_json::json!({
            "code": self.code,
            "message": self.message,
            "providerCompletionUnknown": self.provider_completion_unknown,
        })
    }
}

async fn emit_failed_result(
    call_id: &str,
    emitter: &dyn TurnItemEmitter,
    prompt: &str,
    provider_usage: Option<ImageGenerationUsage>,
    failure: ImageFailure,
) {
    let item = ImageGenerationItem {
        id: call_id.to_string(),
        status: ImageGenerationStatus::Failed.as_str().to_owned(),
        revised_prompt: Some(prompt.to_string()),
        result: None,
        error: Some(failure.event_error()),
        saved_path: None,
        provider_usage,
    };
    let _ = publish_image_completion(emitter, item).await;
}

async fn persist_generated_image(
    fs: &dyn ExecutorFileSystem,
    save_root: Option<&AbsolutePathBuf>,
    thread_id: &str,
    call_id: &str,
    bytes: Vec<u8>,
) -> (Option<AbsolutePathBuf>, &'static str) {
    match save_root {
        Some(save_root) => {
            match bounded_image_phase(
                ImagePhase::Save,
                IMAGE_SAVE_TIMEOUT,
                save_image_generation_result(fs, save_root, thread_id, call_id, bytes),
            )
            .await
            {
                Ok(Ok(path)) => (
                    Some(path),
                    "The generated image was saved on the local filesystem. If the saved path is not readable, use conversation-image selection for subsequent edits.",
                ),
                Ok(Err(error)) => {
                    let output_path = image_generation_artifact_path(save_root, thread_id, call_id);
                    let output_dir = output_path.parent().unwrap_or_else(|| save_root.clone());
                    tracing::warn!(
                        call_id = %call_id,
                        output_dir = %output_dir.display(),
                        "failed to save generated image: {error}"
                    );
                    (
                        None,
                        "The image was generated successfully, but saving it on the Codex host failed. The returned image remains available; use conversation-image selection to edit it without regenerating it.",
                    )
                }
                Err(_) => {
                    tracing::warn!(%call_id, "generated image save did not settle before its deadline");
                    (
                        None,
                        "The image was generated, but the host save did not settle; no saved path was confirmed. The returned image remains available.",
                    )
                }
            }
        }
        None => (
            None,
            "The image was generated successfully. Local saving is not configured; the returned image remains available through conversation-image selection.",
        ),
    }
}

async fn save_image_generation_result(
    fs: &dyn ExecutorFileSystem,
    save_root: &AbsolutePathBuf,
    session_id: &str,
    call_id: &str,
    bytes: Vec<u8>,
) -> io::Result<AbsolutePathBuf> {
    let path = image_generation_artifact_path(save_root, session_id, call_id);
    if let Some(parent) = path.parent() {
        fs.create_directory(
            &PathUri::from_abs_path(&parent),
            CreateDirectoryOptions { recursive: true },
            /*sandbox*/ None,
        )
        .await?;
    }
    fs.write_file(&PathUri::from_abs_path(&path), bytes, /*sandbox*/ None)
        .await?;
    Ok(path)
}

fn generated_image_url(result: &str) -> String {
    format!("data:image/png;base64,{result}")
}

struct GeneratedImageOutput {
    result: Arc<String>,
    output_hint: Option<String>,
}

impl ToolOutput for GeneratedImageOutput {
    /// Avoids copying image bytes into tool-call telemetry.
    fn log_preview(&self) -> String {
        "[generated image]".to_string()
    }

    /// Reports a completed images request as successful tool execution.
    fn success_for_logging(&self) -> bool {
        true
    }

    /// Returns the object consumed by the code-mode `generatedImage()` helper.
    fn code_mode_result(&self, _payload: &ToolPayload) -> Value {
        let mut result = Map::from_iter([(
            "image_url".to_string(),
            Value::String(generated_image_url(&self.result)),
        )]);
        if let Some(output_hint) = &self.output_hint {
            result.insert(
                "output_hint".to_string(),
                Value::String(output_hint.clone()),
            );
        }
        Value::Object(result)
    }

    /// Returns generated bytes and persisted-artifact context for model follow-up.
    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut content = vec![FunctionCallOutputContentItem::InputImage {
            image_url: generated_image_url(&self.result),
            detail: Some(DEFAULT_IMAGE_DETAIL),
        }];
        if let Some(output_hint) = &self.output_hint {
            content.push(FunctionCallOutputContentItem::InputText {
                text: output_hint.clone(),
            });
        }
        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::ContentItems(content),
                success: Some(true),
            },
        }
    }
}

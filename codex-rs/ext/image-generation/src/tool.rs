//! Running one image request from admission to published completion.

mod failure;
mod output;
mod request;
mod saved_image;
mod validation;

use std::future::Future;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use codex_conversation::context::extension_image_generation_output_hint;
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
use codex_tools::ToolExposure;
use codex_utils_absolute_path::AbsolutePathBuf;

use self::request::ImageRequest;
use self::request::image_history_requirement;
use self::request::imagegen_tool_spec;
use self::request::parse_args;
use self::request::request_for_call_args;
use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;
use crate::backend::CodexImagesBackend;
use failure::ImageFailure;
use output::GeneratedImageOutput;
use output::generated_image_url;
use saved_image::IMAGE_SAVE_TIMEOUT;
use saved_image::persist_generated_image;
use validation::validate_generated_image;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const IMAGE_MODEL: &str = "gpt-image-2";
const REFERENCE_PREPARATION_TIMEOUT: Duration = Duration::from_secs(60);
const IMAGE_EVENT_TIMEOUT: Duration = Duration::from_secs(15);
const IMAGE_OPERATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const IMAGE_VALIDATION_TIMEOUT: Duration = Duration::from_secs(30);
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

const STOPPED_AFTER_PROVIDER_RESPONSE: &str =
    "Stopped waiting after the image provider responded. Local image delivery may still finish; do not regenerate automatically.";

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
                    STOPPED_AFTER_PROVIDER_RESPONSE.into(),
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
            format!(
                "Image reference preparation timed out after {} seconds; no provider request was sent.",
                REFERENCE_PREPARATION_TIMEOUT.as_secs(),
            ),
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
                        return Err(report_failed_result(
                            &call_id, emitter.as_ref(), &prompt, None, failure, None,
                        ).await);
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
                    return Err(report_failed_result(
                        &call_id, emitter, &args.prompt, None, failure, None,
                    ).await);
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
                return Err(report_failed_result(
                    &call_id, emitter, &args.prompt, Some(usage), failure, None,
                ).await);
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

const COMPLETION_NOTICE_UNSETTLED: &str =
    "\nThe image is returned here, but its separate completion notification did not settle before the deadline. Do not regenerate automatically.";
const FAILURE_NOTICE_UNSETTLED: &str =
    "\nThe separate image failure notification did not settle before the deadline.";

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
            return Err(report_failed_result(
                call_id, emitter, &prompt, provider_usage, failure, Some(message),
            ).await);
        }
        Err(_) => {
            let failure = ImageFailure::VALIDATION_TIMEOUT;
            return Err(report_failed_result(
                call_id, emitter, &prompt, provider_usage, failure, None,
            ).await);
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
        output_hint.push_str(COMPLETION_NOTICE_UNSETTLED);
    }
    Ok(Box::new(GeneratedImageOutput {
        result,
        output_hint: Some(output_hint),
    }))
}

async fn report_failed_result(
    call_id: &str,
    emitter: &dyn TurnItemEmitter,
    prompt: &str,
    provider_usage: Option<ImageGenerationUsage>,
    failure: ImageFailure,
    model_message: Option<String>,
) -> FunctionCallError {
    let item = ImageGenerationItem {
        id: call_id.to_string(),
        status: ImageGenerationStatus::Failed.as_str().to_owned(),
        revised_prompt: Some(prompt.to_string()),
        result: None,
        error: Some(failure.event_error()),
        saved_path: None,
        provider_usage,
    };
    let mut message = model_message.unwrap_or_else(|| failure.message.to_string());
    if !publish_image_completion(emitter, item).await {
        message.push_str(FAILURE_NOTICE_UNSETTLED);
    }
    FunctionCallError::RespondToModel(message)
}

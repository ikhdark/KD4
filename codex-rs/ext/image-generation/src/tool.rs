use std::collections::HashSet;
use std::future::Future;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageUrl;
use codex_conversation::context::extension_image_generation_output_hint;
use codex_tool_artifacts::image_generation_artifact_path;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::LOCAL_FS;
use codex_extension_api::ConversationHistoryRequirement;
use codex_extension_api::ExtensionTurnItem;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolEnvironment;
use codex_extension_api::ToolExecutor;
use codex_extension_api::ToolName;
use codex_extension_api::ToolOutput;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_api::TurnItemEmitter;
use codex_extension_api::parse_tool_input_schema;
use codex_extension_items::ExtensionItem;
use codex_extension_items::image_generation::ImageGenerationItem;
use codex_extension_items::image_generation::ImageGenerationUsage;
use codex_protocol::models::ContentItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ImageGenerationBeginEvent;
use codex_protocol::protocol::ImageGenerationEndEvent;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolExposure;
use codex_tools::default_namespace_description;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;

use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;
use crate::backend::CodexImagesBackend;

const IMAGE_MODEL: &str = "gpt-image-2";
const MAX_EDIT_IMAGES: usize = 5;
const IMAGE_GENERATION_CANCELLED_MESSAGE: &str = "image generation cancelled";
const IMAGE_OPERATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DROPPED_IMAGE_COMPLETION_GRACE: Duration = Duration::from_secs(30);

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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImagegenArgs {
    prompt: String,
    referenced_image_paths: Option<Vec<String>>,
    num_last_images_to_include: Option<usize>,
}

enum ImageReferences<'a> {
    None,
    Paths(&'a [String]),
    Recent(usize),
}

impl ImagegenArgs {
    fn references(&self) -> Result<ImageReferences<'_>, FunctionCallError> {
        // Keep null and empty path arrays equivalent to an omitted selector.
        let paths = self.referenced_image_paths.as_deref().unwrap_or_default();
        if paths.len() > MAX_EDIT_IMAGES {
            return Err(FunctionCallError::RespondToModel(format!(
                "`referenced_image_paths` must contain at most {MAX_EDIT_IMAGES} paths. \
                 Ask the user to select fewer images or agree to split the request."
            )));
        }
        match (paths.is_empty(), self.num_last_images_to_include) {
            (true, None) => Ok(ImageReferences::None),
            (false, None) => Ok(ImageReferences::Paths(paths)),
            (true, Some(count)) if (1..=MAX_EDIT_IMAGES).contains(&count) => {
                Ok(ImageReferences::Recent(count))
            }
            (true, Some(_)) => Err(FunctionCallError::RespondToModel(format!(
                "`num_last_images_to_include` must be between 1 and {MAX_EDIT_IMAGES}. \
                 Use readable paths for all targets or ask the user to reattach, select fewer, \
                 or agree to split the request."
            ))),
            (false, Some(_)) => Err(FunctionCallError::RespondToModel(
                "provide only one of `referenced_image_paths` or `num_last_images_to_include`"
                    .to_string(),
            )),
        }
    }
}

fn legacy_end_event(item: &ImageGenerationItem) -> EventMsg {
    EventMsg::ImageGenerationEnd(ImageGenerationEndEvent {
        call_id: item.id.clone(),
        status: item.status.clone(),
        revised_prompt: item.revised_prompt.clone(),
        result: item.result.clone(),
        error: item.error.clone(),
        saved_path: item.saved_path.clone(),
    })
}

fn extension_turn_item(item: ImageGenerationItem, legacy_event: EventMsg) -> ExtensionTurnItem {
    ExtensionTurnItem {
        item: ExtensionItem::ImageGeneration(item),
        legacy_events: vec![legacy_event],
    }
}

struct ImageCompletion<F: Future + Send + 'static> {
    call_id: String,
    pending: Option<Pin<Box<F>>>,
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

async fn run_image_completion<F: Future + Send + 'static>(
    call_id: String,
    completion: F,
) -> F::Output {
    let mut completion = ImageCompletion {
        call_id,
        pending: Some(Box::pin(completion)),
    };
    let result = completion
        .pending
        .as_mut()
        .expect("image completion future is pending")
        .await;
    completion.pending = None;
    result
}

async fn publish_image_completion(emitter: &dyn TurnItemEmitter, item: ImageGenerationItem) {
    let legacy_event = legacy_end_event(&item);
    emitter
        .emit_completed(extension_turn_item(item, legacy_event))
        .await;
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
    async fn handle_call(&self, call: ToolCall) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
        let args = parse_args(&call)?;
        let Some(request) = call
            .cancellation_token
            .run_until_cancelled(request_for_call_args(
                &args,
                call.conversation_history.items(),
                call.primary_environment_id.as_deref(),
                &call.environments,
            ))
            .await
        else {
            return Err(cancelled_error());
        };
        let request = request?;
        call.turn_item_emitter
            .emit_started(extension_turn_item(
                ImageGenerationItem {
                    id: call.call_id.clone(),
                    status: "in_progress".to_string(),
                    revised_prompt: None,
                    result: None,
                    error: None,
                    saved_path: None,
                    provider_usage: None,
                },
                EventMsg::ImageGenerationBegin(ImageGenerationBeginEvent {
                    call_id: call.call_id.clone(),
                }),
            ))
            .await;
        let operation = async {
            let result = match request {
                ImageRequest::Generate(request) => self.backend.generate(request).await,
                ImageRequest::Edit(request) => self.backend.edit(request).await,
            }
            .map_err(|err| format!("image generation failed: {err}"))?;
            Ok::<_, String>(result)
        };
        // Bound provider setup, headers and complete body collection together.
        // Dropping a dispatched request cannot establish that generation stopped;
        // never automatically submit a replacement on deadline expiration.
        let operation_result = call
            .cancellation_token
            .run_until_cancelled(async {
                tokio::time::timeout(IMAGE_OPERATION_TIMEOUT, operation)
                    .await
                    .unwrap_or_else(|_| {
                        Err("image generation timed out after 15 minutes; provider completion is unknown if the request was dispatched. No replacement request was submitted automatically.".to_string())
                    })
            })
            .await;
        let operation_result = operation_result
            .ok_or_else(cancelled_error)
            .and_then(|result| result.map_err(FunctionCallError::RespondToModel));
        let ToolCall {
            call_id,
            turn_item_emitter,
            ..
        } = call;
        let save_root = self.save_root.clone();
        let thread_id = self.thread_id.clone();

        // The provider operation is already settled locally. Guard the entire
        // local continuation, including the one terminal publication it selects.
        run_image_completion(call_id.clone(), async move {
            let emitter = turn_item_emitter.as_ref();
            let response = match operation_result {
                Ok(result) => result,
                Err(error) => {
                    emit_failed_result(&call_id, emitter, &args.prompt, None).await;
                    return Err(error);
                }
            };
            let mut usage = response.usage.unwrap_or_default();
            usage.model = Some(IMAGE_MODEL.to_string());
            let Some(data) = response.data.into_iter().next() else {
                emit_failed_result(&call_id, emitter, &args.prompt, Some(usage)).await;
                return Err(FunctionCallError::RespondToModel(
                    "image generation returned no image data".into(),
                ));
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
    let validation = tokio::task::spawn_blocking(move || validate_generated_image(result))
        .await
        .map_err(|error| format!("image validation failed: {error}"))
        .and_then(|result| result);
    let (result, bytes) = match validation {
        Ok(image) => image,
        Err(message) => {
            emit_failed_result(call_id, emitter, &prompt, provider_usage).await;
            return Err(FunctionCallError::RespondToModel(message));
        }
    };
    // After validation, preserve the returned bytes even if saving fails.
    // Only report a saved path after the write has returned successfully.
    let (saved_path, delivery_hint) =
        persist_generated_image(LOCAL_FS.as_ref(), save_root, thread_id, call_id, bytes).await;
    let item = ImageGenerationItem {
        id: call_id.to_string(),
        status: "completed".to_string(),
        revised_prompt: Some(prompt),
        result: Some(result.clone()),
        error: None,
        saved_path: saved_path.clone(),
        provider_usage,
    };
    publish_image_completion(emitter, item).await;
    let saved_hint = saved_path.as_ref().and_then(|output_path| {
        let output_dir = output_path.parent()?;
        extension_image_generation_output_hint(output_dir.display(), output_path.display())
    });
    let output_hint = Some(match saved_hint {
        Some(hint) => format!("{delivery_hint}\n{hint}"),
        None => delivery_hint.to_string(),
    });
    Ok(Box::new(GeneratedImageOutput {
        result,
        output_hint,
    }))
}

/// Validate provider bytes even when persistence is disabled or fails.
fn validate_generated_image(result: String) -> Result<(String, Vec<u8>), String> {
    let result = result.trim();
    if result.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES.div_ceil(3) * 4 {
        return Err("generated image exceeds the image byte limit".to_string());
    }
    let bytes = BASE64_STANDARD
        .decode(result)
        .map_err(|error| format!("generated image contains invalid base64: {error}"))?;
    if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
        return Err("generated image exceeds the image byte limit".to_string());
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("generated image is not a PNG image".to_string());
    }
    let image = load_for_prompt_bytes(
        std::path::Path::new("generated.png"),
        bytes,
        PromptImageMode::Original,
    )
    .map_err(|error| format!("generated image is not a valid PNG: {error}"))?;
    Ok((result.to_string(), image.bytes.to_vec()))
}

fn cancelled_error() -> FunctionCallError {
    FunctionCallError::RespondToModel(IMAGE_GENERATION_CANCELLED_MESSAGE.to_string())
}

fn image_history_requirement(payload: &ToolPayload) -> ConversationHistoryRequirement {
    let ToolPayload::Function { arguments } = payload else {
        return ConversationHistoryRequirement::None;
    };
    if serde_json::from_str::<ImagegenArgs>(arguments)
        .is_ok_and(|args| matches!(args.references(), Ok(ImageReferences::Recent(_))))
    {
        ConversationHistoryRequirement::Full
    } else {
        ConversationHistoryRequirement::None
    }
}

async fn emit_failed_result(
    call_id: &str,
    emitter: &dyn TurnItemEmitter,
    prompt: &str,
    provider_usage: Option<ImageGenerationUsage>,
) {
    let item = ImageGenerationItem {
        id: call_id.to_string(),
        status: "failed".to_string(),
        revised_prompt: Some(prompt.to_string()),
        result: None,
        error: None,
        saved_path: None,
        provider_usage,
    };
    publish_image_completion(emitter, item).await;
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
            match save_image_generation_result(fs, save_root, thread_id, call_id, bytes).await {
                Ok(path) => (
                    Some(path),
                    "The generated image was saved on the Codex host filesystem. This path may not be accessible in a remote primary environment; use conversation-image selection for subsequent edits there.",
                ),
                Err(error) => {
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

#[derive(Debug, PartialEq)]
enum ImageRequest {
    Generate(ImageGenerationRequest),
    Edit(ImageEditRequest),
}

async fn request_for_call_args(
    args: &ImagegenArgs,
    history: &[ResponseItem],
    primary_environment_id: Option<&str>,
    environments: &[ToolEnvironment],
) -> Result<ImageRequest, FunctionCallError> {
    let images = match args.references()? {
        ImageReferences::None => {
            return Ok(ImageRequest::Generate(ImageGenerationRequest {
                prompt: args.prompt.clone(),
                background: Some(ImageBackground::Auto),
                model: IMAGE_MODEL.to_string(),
                n: None,
                quality: Some(ImageQuality::Auto),
                size: Some("auto".to_string()),
            }));
        }
        ImageReferences::Paths(paths) => {
            let Some(primary_environment_id) = primary_environment_id else {
                return Err(FunctionCallError::RespondToModel(
                    "referenced image paths are unavailable in this session".to_string(),
                ));
            };
            let Some(environment) = environments
                .iter()
                .find(|environment| environment.environment_id == primary_environment_id)
            else {
                return Err(FunctionCallError::RespondToModel(
                    "referenced image paths are unavailable because the primary environment is not extension-readable"
                        .to_string(),
                ));
            };
            let mut images = Vec::with_capacity(paths.len());
            for path in paths {
                images.push(image_url(path, environment).await?);
            }
            images
        }
        ImageReferences::Recent(count) => {
            // An ordinal must never fall back to an older surviving image when
            // compaction may have evicted a newer one. Only the post-checkpoint
            // suffix has known chronology; unavailable references require reattachment.
            let images = recent_images(history, count);
            if images.len() != count {
                return Err(FunctionCallError::RespondToModel(format!(
                    "requested the last {count} conversation images, but only {} were available \
                     since the latest compaction checkpoint (or session start). Use readable \
                     paths for all targets or ask the user to reattach the missing images.",
                    images.len()
                )));
            }
            images
        }
    };

    Ok(ImageRequest::Edit(ImageEditRequest {
        images,
        prompt: args.prompt.clone(),
        background: Some(ImageBackground::Auto),
        model: IMAGE_MODEL.to_string(),
        n: None,
        quality: Some(ImageQuality::Auto),
        size: Some("auto".to_string()),
    }))
}

fn recent_images(history: &[ResponseItem], count: usize) -> Vec<ImageUrl> {
    let boundary = history.iter().rposition(|item| match item {
        ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::Message { content, .. } => content.iter().any(|item| {
            matches!(item, ContentItem::InputText { text } if text.starts_with(codex_prompts::SUMMARY_PREFIX))
        }),
        _ => false,
    });
    let history = boundary.map_or(history, |index| &history[index + 1..]);
    let mut function_call_ids = HashSet::new();
    let mut custom_tool_call_ids = HashSet::new();
    for item in history {
        match item {
            ResponseItem::FunctionCall { call_id, .. } => {
                function_call_ids.insert(call_id.as_str());
            }
            ResponseItem::CustomToolCall { call_id, .. } => {
                custom_tool_call_ids.insert(call_id.as_str());
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Message { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCallOutput { .. }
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

    let mut images = Vec::with_capacity(count);
    'history: for item in history.iter().rev() {
        let remaining = count - images.len();
        let mut image_urls = Vec::new();
        match item {
            ResponseItem::Message { content, .. } => {
                image_urls.extend(
                    content
                        .iter()
                        .rev()
                        .filter_map(|item| match item {
                            ContentItem::InputImage { image_url, .. } => Some(image_url),
                            ContentItem::InputText { .. }
                            | ContentItem::OutputText { .. }
                            | ContentItem::Refusal { .. } => None,
                        })
                        .take(remaining)
                        .cloned(),
                );
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            } if function_call_ids.contains(call_id.as_str()) => {
                image_urls.extend(output_image_urls(output).take(remaining).cloned());
            }
            ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } if custom_tool_call_ids.contains(call_id.as_str()) => {
                image_urls.extend(output_image_urls(output).take(remaining).cloned());
            }
            ResponseItem::ImageGenerationCall {
                result: Some(result),
                ..
            } if !result.is_empty() => {
                image_urls.push(format!("data:image/png;base64,{result}"));
            }
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => {}
        }
        for image_url in image_urls {
            images.push(ImageUrl { image_url });
            if images.len() == count {
                break 'history;
            }
        }
    }
    images.reverse();
    images
}

/// Extracts image URLs from a tool output in newest-first order.
fn output_image_urls(output: &FunctionCallOutputPayload) -> impl Iterator<Item = &String> + '_ {
    output
        .content_items()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(|item| match item {
            FunctionCallOutputContentItem::InputImage { image_url, .. } => Some(image_url),
            FunctionCallOutputContentItem::InputText { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
        })
}

async fn image_url(
    path: &str,
    environment: &ToolEnvironment,
) -> Result<ImageUrl, FunctionCallError> {
    let path_uri = environment.cwd.join(path).map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "invalid referenced image path `{path}`: {error}"
        ))
    })?;
    let sandbox = environment.file_system_sandbox_context.clone();
    let bytes = environment
        .file_system
        .read_file_bounded(&path_uri, MAX_PROMPT_IMAGE_SOURCE_BYTES, Some(&sandbox))
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "unable to read referenced image at `{path}`: {error}"
            ))
        })?
        .ok_or_else(|| FunctionCallError::RespondToModel(format!(
            "referenced image at `{path}` changed while being read or exceeds the {MAX_PROMPT_IMAGE_SOURCE_BYTES} byte limit"
        )))?;
    // Decoder diagnostics may use a presentation path; filesystem admission must
    // use the selected environment's URI, never a host-native absolute path.
    let image_path = path_uri.to_path_buf();
    let image = tokio::task::spawn_blocking(move || {
        load_for_prompt_bytes(image_path.as_path(), bytes, PromptImageMode::Original)
    })
    .await
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!("image preparation failed: {error}"))
    })?
    .map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "unable to process referenced image at `{path}`: {error}"
        ))
    })?;
    Ok(ImageUrl {
        image_url: image.into_data_url(),
    })
}

/// Parses the strict model-facing arguments for an image-generation call.
fn parse_args(call: &ToolCall) -> Result<ImagegenArgs, FunctionCallError> {
    serde_json::from_str(call.function_arguments()?)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

/// Builds the namespace function schema exposed to the model.
fn imagegen_tool_spec() -> ToolSpec {
    // The backend reserves this name and requires its original wire schema.
    // Deriving it from ImagegenArgs leaked bounds once the generic schema
    // parser learned to preserve them. Keep runtime limits in request_for_call_args.
    let input_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string" },
            "referenced_image_paths": {
                "type": ["array", "null"],
                "items": { "type": "string" }
            },
            "num_last_images_to_include": { "type": ["integer", "null"] }
        },
        "required": ["prompt"],
        "additionalProperties": false
    });
    ToolSpec::Namespace(ResponsesApiNamespace {
        name: IMAGE_GEN_NAMESPACE.to_string(),
        description: default_namespace_description(IMAGE_GEN_NAMESPACE),
        tools: vec![ResponsesApiNamespaceTool::Function(ResponsesApiTool {
            name: IMAGEGEN_TOOL_NAME.to_string(),
            description: format!(
                "Generate or edit images directly unless the user requests another workflow. \
                 Do not reconfirm unless required inputs are unavailable. Omit both selectors for \
                 text-only generation; references for a new composition also use the edit endpoint. \
                 Inspect unseen local images with `view_image`. Use `referenced_image_paths` when \
                 all targets have paths readable in the primary environment (relative to its cwd). \
                 Otherwise use the smallest `num_last_images_to_include` covering all targets since \
                 the latest compaction checkpoint, or since session start if there is no checkpoint. \
                 Use one selector, up to {MAX_EDIT_IMAGES} images, without dropping targets. \
                 If no selector fits, explain why and ask to reattach, narrow, or agree to split. \
                 In Code Mode use `generatedImage(result)`. For image-only requests, let the image \
                 stand alone; otherwise finish saving, integration, and verification and report \
                 final paths. Authorized local post-processing, including chroma-key removal for \
                 transparency, is allowed; preserve the generated original."
            ),
            strict: false,
            parameters: parse_tool_input_schema(&input_schema)
                .unwrap_or_else(|err| panic!("imagegen input schema should parse: {err}")),
            output_schema: None,
            defer_loading: None,
        })],
    })
}

struct GeneratedImageOutput {
    result: String,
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
            Value::String(format!("data:image/png;base64,{}", self.result)),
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
            image_url: format!("data:image/png;base64,{}", self.result),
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

use std::collections::HashSet;

use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageUrl;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_extension_api::ConversationHistoryRequirement;
use codex_extension_api::FunctionCallError;
use codex_extension_api::ToolCall;
use codex_extension_api::ToolEnvironment;
use codex_extension_api::ToolPayload;
use codex_extension_api::ToolSpec;
use codex_extension_api::parse_tool_input_schema;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseItem;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;
use codex_tools::default_namespace_description;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_path_uri::PathUri;
use futures::TryStreamExt;
use futures::stream::FuturesOrdered;
use serde::Deserialize;

use super::IMAGE_MODEL;
use super::process_image;
use crate::IMAGE_GEN_NAMESPACE;
use crate::IMAGEGEN_TOOL_NAME;

const MAX_EDIT_IMAGES: usize = 5;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImagegenArgs {
    pub(super) prompt: String,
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

pub(super) fn image_history_requirement(payload: &ToolPayload) -> ConversationHistoryRequirement {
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

#[derive(Debug, PartialEq)]
pub(super) enum ImageRequest {
    Generate(ImageGenerationRequest),
    Edit(ImageEditRequest),
}

pub(super) async fn request_for_call_args(
    args: &ImagegenArgs,
    history: &[ResponseItem],
    local_environment: &ToolEnvironment,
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
            let (cwd, file_system, sandbox) = match local_environment {
                ToolEnvironment::Ready {
                    cwd,
                    file_system,
                    file_system_sandbox_context,
                } => Ok((
                    cwd,
                    file_system.as_ref(),
                    file_system_sandbox_context.as_ref(),
                )),
                ToolEnvironment::Starting => Err("was not ready when this action was sampled"),
                ToolEnvironment::Failed => Err("failed to start"),
                ToolEnvironment::Unavailable => Err("is unavailable"),
            }
            .map_err(|reason| {
                FunctionCallError::RespondToModel(format!(
                    "Referenced image paths cannot be read: the local execution environment {reason}. No provider request was sent."
                ))
            })?;
            // references() bounds this queue. Keep argument order without carrying a
            // closure that returns a borrowing future across the await.
            let mut pending = FuturesOrdered::new();
            for path in paths {
                pending.push_back(image_url(path, cwd, file_system, sandbox));
            }
            pending.try_collect().await?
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

fn is_image_history_boundary(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Compaction { .. })
}

fn recent_images(history: &[ResponseItem], count: usize) -> Vec<ImageUrl> {
    // Most recent images come from messages. Walk only as far as needed, and
    // do not look up tool calls at all unless an output actually has an image.
    // The independent lookup preserves the old same-suffix pairing rule even
    // for an output restored out of order. Both cursors move only backwards.
    let mut calls = history
        .iter()
        .rev()
        .take_while(|item| !is_image_history_boundary(item))
        .filter_map(|item| match item {
            ResponseItem::FunctionCall { call_id, .. } => Some((false, call_id.as_str())),
            ResponseItem::CustomToolCall { call_id, .. } => Some((true, call_id.as_str())),
            _ => None,
        });
    let mut seen_calls = HashSet::new();

    let mut images = Vec::with_capacity(count);
    for item in history.iter().rev() {
        if is_image_history_boundary(item) {
            break;
        }
        let remaining = count - images.len();
        match item {
            ResponseItem::Message { content, .. } => {
                images.extend(
                    content
                        .iter()
                        .rev()
                        .filter_map(|item| match item {
                            ContentItem::InputImage { image_url, .. } => Some(image_url),
                            _ => None,
                        })
                        .take(remaining)
                        .map(|image_url| ImageUrl {
                            image_url: image_url.clone(),
                        }),
                );
            }
            ResponseItem::FunctionCallOutput {
                call_id, output, ..
            }
            | ResponseItem::CustomToolCallOutput {
                call_id, output, ..
            } => {
                let mut urls = output_image_urls(output).peekable();
                if urls.peek().is_some() {
                    let target = (
                        matches!(item, ResponseItem::CustomToolCallOutput { .. }),
                        call_id.as_str(),
                    );
                    if seen_calls.contains(&target)
                        || calls.any(|call| {
                            seen_calls.insert(call);
                            call == target
                        })
                    {
                        images.extend(urls.take(remaining).map(|image_url| ImageUrl {
                            image_url: image_url.clone(),
                        }));
                    }
                }
            }
            ResponseItem::ImageGenerationCall {
                result: Some(result),
                ..
            } if !result.is_empty() => {
                images.push(ImageUrl {
                    image_url: format!("data:image/png;base64,{result}"),
                });
            }
            _ => {}
        }
        if images.len() == count {
            break;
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
    cwd: &PathUri,
    file_system: &dyn ExecutorFileSystem,
    sandbox: &FileSystemSandboxContext,
) -> Result<ImageUrl, FunctionCallError> {
    let path_uri = cwd.join(path).map_err(|error| {
        FunctionCallError::RespondToModel(format!(
            "invalid referenced image path `{path}`: {error}"
        ))
    })?;
    let bytes = file_system
        .read_file_bounded(&path_uri, MAX_PROMPT_IMAGE_SOURCE_BYTES, Some(sandbox))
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
    // use the captured local executor's filesystem and sandbox.
    let image_path = path_uri.to_path_buf();
    let image = process_image(move || {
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
pub(super) fn parse_args(call: &ToolCall) -> Result<ImagegenArgs, FunctionCallError> {
    serde_json::from_str(call.function_arguments()?)
        .map_err(|err| FunctionCallError::RespondToModel(err.to_string()))
}

/// Builds the namespace function schema exposed to the model.
pub(super) fn imagegen_tool_spec() -> ToolSpec {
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
                 all targets have paths readable by the local executor (relative to the captured cwd). \
                 Otherwise use the smallest `num_last_images_to_include` covering all targets since \
                 the latest compaction checkpoint, or since session start if there is no checkpoint. \
                 Include recent images only if every selected image is authorized for this request. \
                 Use one selector, up to {MAX_EDIT_IMAGES} images, without dropping targets. \
                 If no selector fits, explain why and ask to reattach, narrow, or agree to split. \
                 In Code Mode use `generatedImage(result)`. For preview-only requests, let the image \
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

use codex_protocol::items::ImageViewItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::openai_models::InputModality;
use codex_utils_image::ImageProcessingError;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_image::PromptImageMode;
use codex_utils_image::PromptImageRegion;
use codex_utils_image::data_url_from_bytes;
use codex_utils_image::load_for_prompt_bytes;
use codex_utils_image::load_region_for_prompt_bytes;
use serde::Deserialize;
use std::sync::Arc;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use codex_tools::builtin_specs::ViewImageToolOptions;
use codex_tools::builtin_specs::create_view_image_tool;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::unsupported_payload;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::can_request_original_image_detail;

const CORRECT_IMAGE_REGION: &str =
    "Choose a rectangle inside the source, or omit `region` to view the whole image.";
const VIEW_IMAGE_SOURCE_DESCRIPTION: &str = "Inspect a local image when visual context is needed.";
const ORIGINAL_DETAIL_UNAVAILABLE: &str =
    "view_image.detail `original` is unavailable for the current model; use `low`, `high`, or omit `detail` for default high resized behavior";
const ANIMATION_NOTICE: &str =
    " The source contains animation; the region comes from its static first/default image and other frames have not been analyzed.";

fn image_detail_unsupported(detail: impl std::fmt::Display) -> String {
    format!(
        "view_image.detail only supports `low`, `high` or `original`; omit `detail` for default high resized behavior, got `{detail}`"
    )
}

fn orientation_notice(orientation: impl std::fmt::Display) -> String {
    format!(
        " The source carries EXIF orientation {orientation}, retained here; the region addresses stored pixels before that orientation."
    )
}

fn region_notice(
    PromptImageRegion { x, y, width, height }: PromptImageRegion,
    (source_width, source_height): (u32, u32),
    orientation_notice: &str,
    animation_notice: &str,
) -> String {
    format!(
        "This image is only the {width}x{height} region at ({x}, {y}) of the {source_width}x{source_height} source, in stored pixel coordinates; the rest of the source is not shown.{orientation_notice}{animation_notice}"
    )
}

pub struct ViewImageHandler {
    options: ViewImageToolOptions,
}

impl Default for ViewImageHandler {
    fn default() -> Self {
        Self {
            options: ViewImageToolOptions {
                can_request_original_image_detail: false,
            },
        }
    }
}

impl ViewImageHandler {
    pub(crate) fn new(options: ViewImageToolOptions) -> Self {
        Self { options }
    }
}

const VIEW_IMAGE_UNSUPPORTED_MESSAGE: &str =
    "view_image is not allowed because you do not support image inputs";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewImageArgs {
    path: String,
    detail: Option<String>,
    region: Option<ViewImageRegionArgs>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewImageRegionArgs {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// A decoder-accepted region the source cannot satisfy. Nothing was shown.
fn region_refusal(message: String, expected: String) -> FunctionCallError {
    use codex_protocol::tool_failure::ToolFailure;
    FunctionCallError::structured(ToolFailure::invalid_field_refusal(
        message,
        "view_image_region",
        "/region",
        expected,
        CORRECT_IMAGE_REGION,
    ))
}

impl ToolExecutor<ToolInvocation> for ViewImageHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("view_image")
    }

    fn spec(&self) -> ToolSpec {
        create_view_image_tool(self.options)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        ToolSearchInfo::from_tool_spec(
            registered_spec,
            Some(ToolSearchSourceInfo {
                name: "Images".to_string(),
                description: Some(VIEW_IMAGE_SOURCE_DESCRIPTION.to_string()),
            }),
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        // Every legacy failure precedes the image-view item events; the file
        // was only read.
        Box::pin(async move {
            self.handle_call(invocation)
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl ViewImageHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        if !invocation
            .step_context
            .turn
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
        {
            return Err(FunctionCallError::RespondToModel(
                VIEW_IMAGE_UNSUPPORTED_MESSAGE.to_string(),
            ));
        }

        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            payload,
            call_id,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(unsupported_payload("view_image")));
            }
        };

        let ViewImageArgs { path, detail, region } = parse_arguments(&arguments)?;
        // `high` is the explicit spelling of the default resized path.
        // Other string values remain invalid rather than being silently reinterpreted.
        let image_detail = match detail.as_deref() {
            None | Some("high") => DEFAULT_IMAGE_DETAIL,
            Some("low") => ImageDetail::Low,
            Some("original") => {
                if !can_request_original_image_detail(&turn.model_info) {
                    return Err(FunctionCallError::RespondToModel(
                        ORIGINAL_DETAIL_UNAVAILABLE.to_string(),
                    ));
                }
                ImageDetail::Original
            }
            Some(detail) => {
                return Err(FunctionCallError::RespondToModel(image_detail_unsupported(detail)));
            }
        };

        let Some(turn_environment) = wait_for_tool_environment(
            &step_context.environments,
            &cancellation_token,
        )
        .await?
        else {
            return Err(FunctionCallError::RespondToModel(
                "view_image is unavailable in this session".to_string(),
            ));
        };
        let path_uri = turn_environment.cwd().join(&path).map_err(|err| {
            FunctionCallError::RespondToModel(format!(
                "unable to resolve image path `{path}` against environment cwd `{}`: {err}",
                turn_environment.cwd(),
            ))
        })?;
        let model_visible_path = path_uri.inferred_native_path_string();
        let fs = turn_environment.environment.get_filesystem();

        let metadata = fs
            .get_metadata(&path_uri)
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to locate image at `{model_visible_path}`: {error}"
                ))
            })?;

        if !metadata.is_file {
            return Err(FunctionCallError::RespondToModel(format!(
                "image path `{model_visible_path}` is not a file"
            )));
        }
        if metadata.size > MAX_PROMPT_IMAGE_SOURCE_BYTES as u64 {
            return Err(FunctionCallError::RespondToModel(format!(
                "image at `{model_visible_path}` is too large: {} bytes exceeds the view_image limit of {MAX_PROMPT_IMAGE_SOURCE_BYTES} bytes",
                metadata.size
            )));
        }
        let mut file_bytes = fs
            .read_file_bounded(&path_uri, MAX_PROMPT_IMAGE_SOURCE_BYTES)
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to read image at `{model_visible_path}`: {error}"
                ))
            })?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(format!(
                    "unable to read image at `{model_visible_path}`: the file changed while being read or exceeds the view_image limit of {MAX_PROMPT_IMAGE_SOURCE_BYTES} bytes"
                ))
            })?;
        let decode_error = |error: ImageProcessingError| {
            FunctionCallError::RespondToModel(format!(
                "unable to decode image at `{model_visible_path}`: {error}"
            ))
        };

        let mut selection = None;
        let mut selected_bytes: Option<Arc<[u8]>> = None;
        if let Some(ViewImageRegionArgs { x, y, width, height }) = region {
            // Cut the region from the decoded source at source resolution and
            // keep it lossless; the history insertion path then applies `detail`
            // to the selection. This decode also validates the source.
            let region = PromptImageRegion { x, y, width, height };
            let selection_path = model_visible_path.clone();
            let source_bytes = std::mem::take(&mut file_bytes);
            let selected = tokio::task::spawn_blocking(move || {
                load_region_for_prompt_bytes(
                    std::path::Path::new(&selection_path),
                    source_bytes,
                    PromptImageMode::Original,
                    region,
                )
            });
            let image = tokio_util::task::AbortOnDropHandle::new(selected)
                .await
                .map_err(|error| {
                    FunctionCallError::RespondToModel(format!(
                        "unable to select image region at `{model_visible_path}`: {error}"
                    ))
                })?
                .map_err(|error| match &error {
                    ImageProcessingError::InvalidRegion { source_width, source_height, .. } => {
                        region_refusal(
                            format!("view_image.region rejected for `{model_visible_path}`: {error}"),
                            format!(
                                "a non-empty pixel rectangle inside the {source_width}x{source_height} source image"
                            ),
                        )
                    }
                    _ => decode_error(error),
                })?;
            if image.bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
                return Err(region_refusal(
                    format!(
                        "view_image.region rejected for `{model_visible_path}`: the selection encodes to {} bytes, above the view_image limit of {MAX_PROMPT_IMAGE_SOURCE_BYTES} bytes",
                        image.bytes.len()
                    ),
                    "a smaller pixel rectangle".to_string(),
                ));
            }
            let orientation_notice = image.region_exif_orientation.map_or_else(String::new, orientation_notice);
            let animation_notice = if image.animation_present {
                ANIMATION_NOTICE
            } else {
                ""
            };
            selection = Some(ViewImageSelection {
                region,
                source_dimensions: image.source_dimensions,
                notice: region_notice(region, image.source_dimensions, &orientation_notice, animation_notice),
            });
            selected_bytes = Some(image.bytes);
        } else if matches!(source, ToolCallSource::CodeMode { .. }) {
            // Nested results can be inspected without entering image history.
            // Validate before reporting success, while preserving source bytes;
            // direct output already decodes once in the history insertion path.
            let validation_path = model_visible_path.clone();
            let validation = tokio::task::spawn_blocking(move || {
                load_for_prompt_bytes(
                    std::path::Path::new(&validation_path),
                    file_bytes.clone(),
                    PromptImageMode::Original,
                )
                .map(|_| file_bytes)
            });
            file_bytes = tokio_util::task::AbortOnDropHandle::new(validation)
            .await
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "unable to validate image at `{model_visible_path}`: {error}"
                ))
            })?
            .map_err(decode_error)?;
        }

        // The history insertion path owns image decoding and resizing.
        let image_url = data_url_from_bytes(
            "application/octet-stream",
            selected_bytes.as_deref().unwrap_or(&file_bytes),
        );

        let item = TurnItem::ImageView(ImageViewItem {
            environment: Some(turn_environment.provenance()),
            id: call_id,
            path: path_uri,
        });
        session.emit_turn_item_started(turn.as_ref(), &item).await;
        session.emit_turn_item_completed(turn.as_ref(), item).await;

        Ok(boxed_tool_output(ViewImageOutput {
            image_url,
            image_detail,
            selection,
        }))
    }
}

impl CoreToolRuntime for ViewImageHandler {}

pub struct ViewImageOutput {
    image_url: String,
    image_detail: ImageDetail,
    selection: Option<ViewImageSelection>,
}

/// What a region view shows, so a crop is never mistaken for the whole source.
struct ViewImageSelection {
    region: PromptImageRegion,
    source_dimensions: (u32, u32),
    notice: String,
}

impl ToolOutput for ViewImageOutput {
    fn log_preview(&self) -> String {
        format!("<image data URL omitted: {} bytes>", self.image_url.len())
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn to_response_item(&self, call_id: &str, _payload: &ToolPayload) -> ResponseInputItem {
        let mut content = vec![FunctionCallOutputContentItem::InputImage {
            image_url: self.image_url.clone(),
            detail: Some(self.image_detail),
        }];
        if let Some(selection) = &self.selection {
            content.push(FunctionCallOutputContentItem::InputText {
                text: selection.notice.clone(),
            });
        }
        let body = FunctionCallOutputBody::ContentItems(content);
        let output = FunctionCallOutputPayload {
            body,
            success: Some(true),
        };

        ResponseInputItem::FunctionCallOutput {
            call_id: call_id.to_string(),
            output,
        }
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> serde_json::Value {
        let mut result = serde_json::json!({
            "image_url": self.image_url,
            "detail": self.image_detail
        });
        if let Some(selection) = &self.selection {
            let PromptImageRegion { x, y, width, height } = selection.region;
            result["region"] = serde_json::json!({"x": x, "y": y, "width": width, "height": height});
            result["source_width"] = selection.source_dimensions.0.into();
            result["source_height"] = selection.source_dimensions.1.into();
            result["notice"] = selection.notice.clone().into();
        }
        result
    }
}


use crate::FunctionCallError;
use crate::context_manager::estimate_image_bytes;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::FunctionToolFailureOutput;
use crate::tools::context::FunctionToolOutput;
use crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolExposure;
use base64::engine::general_purpose::STANDARD;
use base64::read::DecoderReader;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageUrlKind;
use codex_protocol::models::classify_image_url;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::default_namespace_description;
use codex_tools::dynamic_tool_to_responses_api_tool;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

// Avoid occupying async workers or creating one blocking decoder per call.
// Queued calls own their response; cancellation can skip further costly work.
static DYNAMIC_IMAGE_VALIDATORS: Semaphore = Semaphore::const_new(2);

const MISSING_FAILURE_DETAIL: &str =
    "Dynamic tool reported failure without a textual explanation. Check the operation's state before retrying.";

pub struct DynamicToolHandler {
    tool_name: ToolName,
    spec: ToolSpec,
    exposure: ToolExposure,
}

impl DynamicToolHandler {
    pub fn new(tool: &DynamicToolFunctionSpec) -> Result<Self, serde_json::Error> {
        Self::from_parts(tool, /*namespace*/ None)
    }

    pub fn new_in_namespace(
        namespace: &DynamicToolNamespaceSpec,
        tool: &DynamicToolFunctionSpec,
    ) -> Result<Self, serde_json::Error> {
        Self::from_parts(tool, Some(namespace))
    }

    fn from_parts(
        tool: &DynamicToolFunctionSpec,
        namespace: Option<&DynamicToolNamespaceSpec>,
    ) -> Result<Self, serde_json::Error> {
        let tool_name = ToolName::new(
            namespace.map(|namespace| namespace.name.clone()),
            tool.name.clone(),
        );
        let mut output_tool = dynamic_tool_to_responses_api_tool(tool)?;
        // Exposure controls deferral; tool search restores this marker for deferred results.
        output_tool.defer_loading = None;
        let spec = match namespace {
            Some(namespace) => ToolSpec::Namespace(ResponsesApiNamespace {
                name: namespace.name.clone(),
                description: if namespace.description.trim().is_empty() {
                    default_namespace_description(&namespace.name)
                } else {
                    namespace.description.clone()
                },
                tools: vec![ResponsesApiNamespaceTool::Function(output_tool)],
            }),
            None => ToolSpec::Function(output_tool),
        };
        Ok(Self {
            tool_name,
            spec,
            exposure: if tool.defer_loading {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            },
        })
    }
}

impl ToolExecutor<ToolInvocation> for DynamicToolHandler {
    fn tool_name(&self) -> ToolName {
        self.tool_name.clone()
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        let source = match registered_spec {
            ToolSpec::Namespace(namespace) => ToolSearchSourceInfo {
                name: namespace.name.clone(),
                description: Some(namespace.description.clone()),
            },
            _ => ToolSearchSourceInfo {
                name: "Dynamic tools".to_string(),
                description: Some("Tools provided by the current Codex thread.".to_string()),
            },
        };
        ToolSearchInfo::from_tool_spec(registered_spec, Some(source))
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl DynamicToolHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            call_id,
            payload,
            cancellation_token,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(
                    "dynamic tool handler received unsupported payload".to_string(),
                ));
            }
        };

        let args: Value = parse_arguments(&arguments)?;
        let (response, missing_failure_detail, unscreened_images) = request_dynamic_tool(
            &session,
            &turn,
            call_id.clone(),
            self.tool_name.clone(),
            args,
            cancellation_token,
        )
        .await?;

        let DynamicToolResponse {
            content_items,
            success,
        } = response;
        let mut body = content_items
            .into_iter()
            .map(FunctionCallOutputContentItem::from)
            .collect::<Vec<_>>();
        // The success flag is internal metadata, not part of the provider wire
        // payload or the default code-mode result. Preserve a reported failure
        // in both consumers without replacing the client's multimodal evidence.
        if !success {
            body.insert(
                0,
                FunctionCallOutputContentItem::InputText {
                    text: missing_failure_detail
                        .unwrap_or("Dynamic tool response has success=false.")
                        .to_string(),
                },
            );
        }
        // Keep the original opaque URLs available to canonical recovery even
        // when the validation budget or cancellation prevented model delivery.
        let unscreened_count = unscreened_images.len();
        let canonical = (!unscreened_images.is_empty()).then(|| {
            let mut canonical = Vec::with_capacity(body.len().saturating_add(unscreened_count));
            let mut deferred = unscreened_images.into_iter().peekable();
            for (i, item) in body.iter().enumerate() {
                while deferred.peek().is_some_and(|(at, _)| at + usize::from(!success) == i) {
                    if let Some((_, item)) = deferred.next() {
                        canonical.push(item.into());
                    }
                }
                canonical.push(item.clone());
            }
            canonical.extend(deferred.map(|(_, item)| item.into()));
            canonical
        });
        let mut output = if matches!(source, ToolCallSource::Direct)
            && body.iter().any(|item| matches!(item, FunctionCallOutputContentItem::InputImage { .. }))
        {
            let image_tokens = step_context.model_output_token_limit(&session, 8_000).await;
            project_dynamic_images(body, success, image_tokens)
        } else {
            FunctionToolOutput::from_content(body, Some(success))
        };
        if let Some(canonical) = canonical {
            output = output.with_canonical_body(canonical);
            output.essential_inline.insert(VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(), Value::Bool(true));
            output.essential_inline.insert(
                "dynamic_images_validation_deferred".to_string(),
                Value::from(unscreened_count),
            );
        }
        if success {
            Ok(boxed_tool_output(output))
        } else {
            // The client ended the request, but success=false supplies no
            // claim about what it already did. Keep its content verbatim.
            let failure = dynamic_failure_receipt(
                ToolFailure::new(
                    ToolFailureCode::Failed,
                    "The dynamic client reported failure; external effects are unknown.",
                )
                .with_completed_execution(),
                &turn,
                &call_id,
                "response_failure",
            );
            Ok(boxed_tool_output(FunctionToolFailureOutput { output, failure }))
        }
    }
}

impl CoreToolRuntime for DynamicToolHandler {
    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }
}

fn project_dynamic_images(
    body: Vec<FunctionCallOutputContentItem>,
    success: bool,
    image_tokens: usize,
) -> FunctionToolOutput {
    // Typed images bypass the shared text limit. Charge the same resized-image
    // estimate as prompt admission, and bound aggregate source bytes separately.
    // Keep room for one supported image even when the text allowance is tighter.
    let per_image_tokens =
        (estimate_image_bytes("", None).max(1) as usize).div_ceil(4);
    let max_images = (image_tokens / per_image_tokens).max(1);
    let max_image_bytes = dynamic_image_url_budget();
    let mut remaining_images = max_images;
    let mut remaining_bytes = max_image_bytes;
    let mut keep = |item: &FunctionCallOutputContentItem| {
        if let FunctionCallOutputContentItem::InputImage { image_url, .. } = item {
            if remaining_images == 0 || image_url.len() > remaining_bytes {
                return false;
            }
            remaining_images -= 1;
            remaining_bytes -= image_url.len();
        }
        true
    };
    let Some(first_omitted) = body.iter().position(|item| !keep(item)) else {
        return FunctionToolOutput::from_content(body, Some(success));
    };
    let mut visible = body[..first_omitted].to_vec();
    visible.extend(body[first_omitted + 1..].iter().filter(|item| keep(item)).cloned());
    let omitted = body.len() - visible.len();
    visible.insert(0, FunctionCallOutputContentItem::InputText {
        text: format!("Omitted {omitted} dynamic image item(s) from model delivery due to the output budget; do not rerun the operation just to recover its output."),
    });

    let mut output = FunctionToolOutput::from_content(visible, Some(success)).with_canonical_body(body);
    // Request the existing canonical artifact path even when the reduced result
    // now fits. A locator is published only by the shared retention owner.
    output.essential_inline.insert(VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(), Value::Bool(true));
    output.essential_inline.insert("dynamic_images_omitted".to_string(), Value::from(omitted));
    output
}

type DeferredDynamicImages = Vec<(usize, DynamicToolCallOutputContentItem)>;

fn dynamic_image_url_budget() -> usize {
    base64::encoded_len(MAX_PROMPT_IMAGE_SOURCE_BYTES, true)
        .unwrap_or(usize::MAX)
        .saturating_add(4096)
}

enum DynamicImageValidation {
    Valid,
    Invalid(&'static str),
    Deferred,
}

fn validate_dynamic_image_url(
    image_url: &str,
    cancellation: &CancellationToken,
) -> DynamicImageValidation {
    use DynamicImageValidation::{Deferred, Invalid, Valid};
    match classify_image_url(image_url) {
        ImageUrlKind::Remote => {
            return Invalid("remote image URLs are not supported; use an inline data URL instead");
        }
        ImageUrlKind::Unsupported => {
            return Invalid("unsupported image representation; use an inline base64 data URL instead");
        }
        ImageUrlKind::InlineData => {}
    }

    // Match the model loader without allocating the decoded payload or
    // decoding its pixels. A fixed work slice bounds cancellation latency.
    let Some((metadata, encoded)) = image_url["data:".len()..].split_once(',') else {
        return Invalid("inline image data URL is missing its comma separator");
    };
    if !metadata.split(';').any(|part| part.eq_ignore_ascii_case("base64")) {
        return Invalid("only inline base64 image data URLs are supported");
    }
    if encoded.is_empty() {
        return Invalid("inline image data URL has an empty payload");
    }
    let encoded_limit = base64::encoded_len(MAX_PROMPT_IMAGE_SOURCE_BYTES, true)
        .unwrap_or(usize::MAX);
    if encoded.len() > encoded_limit {
        return Invalid("inline image data URL exceeds the supported size limit");
    }
    let mut decoder = DecoderReader::new(encoded.as_bytes(), &STANDARD);
    let mut buffer = [0_u8; 16 * 1024];
    let mut decoded = 0;
    loop {
        if cancellation.is_cancelled() {
            return Deferred;
        }
        match decoder.read(&mut buffer) {
            Ok(0) => return Valid,
            Ok(count) => {
                decoded += count;
                if decoded > MAX_PROMPT_IMAGE_SOURCE_BYTES {
                    return Invalid("inline image data URL exceeds the supported size limit");
                }
            }
            Err(_) => return Invalid("inline image data URL contains invalid base64"),
        }
    }
}

fn screen_dynamic_images(
    mut response: DynamicToolResponse,
    cancellation: &CancellationToken,
    validation_admitted: bool,
) -> (DynamicToolResponse, DeferredDynamicImages) {
    let mut remaining = if validation_admitted { dynamic_image_url_budget() } else { 0 };
    let mut omitted = 0;
    let mut last_reason = None;
    let mut deferred = Vec::new();
    let mut output = Vec::with_capacity(response.content_items.len());
    for item in response.content_items {
        let DynamicToolCallOutputContentItem::InputImage { image_url } = &item else {
            output.push(item);
            continue;
        };
        let validation = if cancellation.is_cancelled() || image_url.len() > remaining {
            DynamicImageValidation::Deferred
        } else {
            // Charge work for invalid inputs too, not just images we display.
            remaining -= image_url.len();
            validate_dynamic_image_url(image_url, cancellation)
        };
        match validation {
            DynamicImageValidation::Valid => output.push(item),
            DynamicImageValidation::Invalid(reason) => {
                omitted += 1;
                last_reason = Some(reason);
            }
            DynamicImageValidation::Deferred => deferred.push((output.len(), item)),
        }
    }
    if let Some(reason) = last_reason {
        output.push(DynamicToolCallOutputContentItem::InputText {
            text: format!(
                "Partial dynamic tool output: omitted {omitted} unsupported image item(s). {reason}. The success flag describes the client's reported execution outcome; output delivery is incomplete."
            ),
        });
    }
    if !deferred.is_empty() {
        output.push(DynamicToolCallOutputContentItem::InputText {
            text: format!(
                "Deferred validation of {} dynamic image item(s) due to the processing budget or cancellation. These images are not in the delivered response. Do not rerun the operation to recover its output.",
                deferred.len()
            ),
        });
    }
    response.content_items = output;
    (response, deferred)
}

async fn validate_dynamic_response(
    response: DynamicToolResponse,
    cancellation: &CancellationToken,
) -> (DynamicToolResponse, DeferredDynamicImages) {
    if !response.content_items.iter().any(|item| {
        matches!(item, DynamicToolCallOutputContentItem::InputImage { .. })
    }) {
        return (response, Vec::new());
    }
    let permit = tokio::select! {
        biased;
        () = cancellation.cancelled() => None,
        permit = DYNAMIC_IMAGE_VALIDATORS.acquire() => permit.ok(),
    };
    let Some(permit) = permit else {
        return screen_dynamic_images(response, cancellation, false);
    };
    let success = response.success;
    let cancellation = cancellation.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        screen_dynamic_images(response, &cancellation, true)
    })
    .await
    {
        Ok(screened) => screened,
        Err(error) => {
            tracing::warn!(%error, "dynamic tool response image validation failed");
            let response = DynamicToolResponse {
                success,
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "The client reported its execution outcome, but response processing failed; do not rerun the operation to recover its output.".to_string(),
                }],
            };
            (response, Vec::new())
        }
    }
}

fn dynamic_failure_receipt(
    mut failure: ToolFailure,
    turn_context: &TurnContext,
    call_id: &str,
    phase: &'static str,
) -> ToolFailure {
    failure.details = Some(serde_json::json!({
        "owner_call_id": format!("{}/{call_id}", turn_context.sub_id),
        "phase": phase,
    }));
    failure
}

fn dynamic_not_admitted(code: ToolFailureCode, message: impl Into<String>) -> ToolFailure {
    let mut failure = ToolFailure::no_effects(code, message);
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    failure
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "active turn checks and dynamic tool response registration must remain atomic"
)]
async fn request_dynamic_tool(
    session: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    call_id: String,
    tool_name: ToolName,
    arguments: Value,
    cancellation_token: CancellationToken,
) -> Result<(DynamicToolResponse, Option<&'static str>, DeferredDynamicImages), FunctionCallError> {
    let namespace = tool_name.namespace;
    let tool = tool_name.name;
    let cleanup = tokio_util::sync::CancellationToken::new();
    let _cleanup_on_drop = cleanup.clone().drop_guard();
    let (tx_response, mut rx_response) = oneshot::channel();
    let event_id = call_id.clone();
    let failure = |failure, phase| {
        FunctionCallError::structured(dynamic_failure_receipt(
            failure,
            turn_context,
            &event_id,
            phase,
        ))
    };
    let originating_turn_state = {
        let mut active = session.active_turn.lock().await;
        let Some(at) = active
            .as_mut()
            .filter(|at| !crate::session::active_turn_has_other_id(at, &turn_context.sub_id))
        else {
            return Err(failure(
                dynamic_not_admitted(
                    ToolFailureCode::StaleInput,
                    "dynamic tool originating turn is no longer active",
                ),
                "originating_turn_inactive",
            ));
        };
        let mut ts = at.turn_state.lock().await;
        ts.try_insert_pending_dynamic_tool(
            call_id.clone(),
            turn_context.sub_id.clone(),
            tx_response,
        )
        .map_err(|_| {
            // No second request was started, but the existing response owner
            // still owns this call ID and may already have dispatched it.
            failure(
                ToolFailure::new(
                    ToolFailureCode::UncertainEffects,
                    format!("dynamic tool call id {event_id} is already pending"),
                ),
                "existing_response_owner",
            )
        })?;
        Arc::clone(&at.turn_state)
    };
    let cleanup_turn_state = Arc::clone(&originating_turn_state);
    let cleanup_key = call_id.clone();
    session.terminal_tasks.spawn(async move {
        cleanup.cancelled().await;
        cleanup_turn_state
            .lock()
            .await
            .remove_closed_pending_dynamic_tool(&cleanup_key);
    });

    let started_at = Instant::now();
    let start_item = TurnItem::DynamicToolCall(DynamicToolCallItem {
        id: call_id.clone(),
        namespace: namespace.clone(),
        tool: tool.clone(),
        arguments: arguments.clone(),
        status: DynamicToolCallStatus::InProgress,
        content_items: None,
        success: None,
        error: None,
        duration: None,
    });
    let start_event = session.turn_item_started_event(turn_context, start_item);
    let append_session = Arc::clone(session);
    let append_event = start_event.clone();
    let append_cancellation = cancellation_token.clone();
    let mut append = Box::pin(async move {
        if append_cancellation.is_cancelled() {
            return false;
        }
        append_session.record_dynamic_tool_event(append_event).await
    });
    // Cancellation can stop observing the ordered append, but cannot revoke
    // admission. Keep the unfinished future for the terminal owner below.
    let recorded = tokio::select! {
        biased;
        () = cancellation_token.cancelled() => None,
        recorded = &mut append => Some(recorded),
    };
    let canonical_start = if recorded.is_some() {
        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => None,
            start = session.dispatch_dynamic_tool_canonical_start(turn_context, start_event) => Some(start),
        }
    } else {
        None
    };
    let mut early_response = None;
    let mut pending_legacy = None;
    let legacy_dispatch_possible = canonical_start.is_some();
    let (canonical_accepted, legacy_accepted, dispatch_finished) =
        if let Some((canonical_accepted, legacy_events)) = canonical_start {
            let legacy_session = Arc::clone(session);
            let legacy_turn = Arc::clone(turn_context);
            let mut legacy = Box::pin(async move {
                legacy_session.dispatch_dynamic_tool_legacy_start(&legacy_turn, legacy_events).await
            });
            let (legacy_accepted, dispatch_finished) = tokio::select! {
                biased;
                response = &mut rx_response, if canonical_accepted => {
                    early_response = Some(response.ok());
                    if early_response.as_ref().is_some_and(Option::is_some) {
                        pending_legacy = Some(legacy);
                    }
                    (false, false)
                }
                () = cancellation_token.cancelled() => (false, false),
                accepted = &mut legacy => (accepted, true),
            };
            (canonical_accepted, legacy_accepted, dispatch_finished)
        } else {
            (false, false, false)
        };
    let returned_before_legacy = pending_legacy.is_some();
    let dispatched = canonical_accepted || legacy_accepted;
    let response = if !dispatched {
        None
    } else if let Some(response) = early_response {
        response
    } else {
        tokio::select! {
            biased;
            response = &mut rx_response => response.ok(),
            () = cancellation_token.cancelled() => None,
        }
    };

    let missing_response = match (canonical_accepted, legacy_accepted, dispatch_finished) {
        (true, true, _) => {
            "dynamic tool call was cancelled or disconnected after dispatch; completion unknown; inspect before retrying"
        }
        (true, false, _) => {
            "dynamic tool canonical start was accepted but the legacy request was not; completion unknown; inspect before retrying"
        }
        (false, true, _) => {
            "dynamic tool legacy request was accepted but the canonical start was not; completion unknown; inspect before retrying"
        }
        (false, false, true) => "dynamic tool start was rejected by the event channel; not dispatched",
        (false, false, false) if legacy_dispatch_possible => {
            "dynamic tool dispatch was interrupted without an acceptance receipt; completion unknown; inspect before retrying"
        }
        (false, false, false) => "dynamic tool call was cancelled before dispatch; not dispatched",
    };
    let missing_failure = || {
        if dispatched {
            failure(
                ToolFailure::new(ToolFailureCode::UncertainEffects, missing_response),
                "response_missing_after_dispatch",
            )
        } else if dispatch_finished {
            failure(
                dynamic_not_admitted(ToolFailureCode::Failed, missing_response),
                "start_rejected",
            )
        } else if legacy_dispatch_possible {
            failure(
                ToolFailure::new(ToolFailureCode::Cancelled, missing_response),
                "start_interrupted",
            )
        } else {
            failure(
                dynamic_not_admitted(ToolFailureCode::Cancelled, missing_response),
                "cancelled_before_dispatch",
            )
        }
    };
    let response = match response {
        Some(response) => {
            // Check client text before adding any host-generated delivery notice.
            let missing_failure_detail = (!response.success
                && !response.content_items.iter().any(|item| {
                    matches!(item, DynamicToolCallOutputContentItem::InputText { text } if !text.trim().is_empty())
                }))
            .then_some(MISSING_FAILURE_DETAIL);
            let (response, deferred) = validate_dynamic_response(response, &cancellation_token).await;
            Some((response, missing_failure_detail, deferred))
        }
        None => None,
    };
    let item = match &response {
        Some((response, missing_failure_detail, _)) => DynamicToolCallItem {
            id: call_id,
            namespace,
            tool,
            arguments,
            status: if response.success {
                DynamicToolCallStatus::Completed
            } else {
                DynamicToolCallStatus::Failed
            },
            content_items: Some(response.content_items.clone()),
            success: Some(response.success),
            error: missing_failure_detail.map(str::to_owned),
            duration: Some(started_at.elapsed()),
        },
        None => DynamicToolCallItem {
            id: call_id,
            namespace,
            tool,
            arguments,
            status: DynamicToolCallStatus::Failed,
            content_items: Some(Vec::new()),
            success: Some(false),
            error: Some(missing_response.to_string()),
            duration: Some(started_at.elapsed()),
        },
    };
    // The pending owner is retired before event backpressure can delay return.
    rx_response.close();
    originating_turn_state
        .lock()
        .await
        .remove_closed_pending_dynamic_tool(&event_id);
    if !dispatched && recorded == Some(false) {
        return Err(missing_failure());
    }
    let terminal_session = Arc::clone(session);
    let terminal_turn = Arc::clone(turn_context);
    let mut terminal = session.terminal_tasks.spawn(async move {
        let item = TurnItem::DynamicToolCall(item);
        if let Some(legacy_start) = pending_legacy {
            terminal_session
                .emit_dynamic_completion_after_legacy_start(&terminal_turn, item, legacy_start)
                .await;
        } else if dispatched {
            terminal_session
                .emit_turn_item_completed_with_legacy_events(&terminal_turn, item, legacy_accepted)
                .await;
        } else if recorded == Some(true) || (recorded.is_none() && append.await) {
            // If cancellation won during ordered append, settle that same
            // future here. It may already own a writer admission. Do not
            // dispatch a new live start after the response owner has retired.
            terminal_session
                .record_dynamic_tool_completion(&terminal_turn, item)
                .await;
        }
    });
    if !returned_before_legacy {
        // Bound only the observation. Dropping the join handle detaches the one
        // tracked publisher without interrupting persistence or either event path.
        tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(30), &mut terminal) => {
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(call_id = %event_id, %error, "dynamic tool completion publisher failed");
                    }
                    Err(_) => {
                        tracing::warn!(call_id = %event_id, "dynamic tool completion observation timed out; publication remains owned");
                    }
                }
            }
            _ = cancellation_token.cancelled() => {},
        }
    }

    response.ok_or_else(missing_failure)
}


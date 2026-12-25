//! Owns the recorded size facts of a tool output.

use codex_protocol::models::ResponseInputItem;
use codex_turn_timing::NativeOperationKind;
use serde::Deserialize;
use serde_json::Value;
use sha2::Sha256;

use crate::FunctionCallError;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::registry::ModelToolProjection;
use crate::tools::registry::provider_read_offer::ProviderReadOffer;
use crate::tools::registry::provider_read_offer::exact_read_offer;
use crate::tools::registry::result::AnyToolResult;

pub(crate) fn record_tool_result_measurement(
    turn: &TurnContext,
    execution_id: &str,
    call_id: &str,
    native_name: Option<&str>,
    owner_history: Option<&Value>,
    result: &Result<AnyToolResult, FunctionCallError>,
) {
    use sha2::Digest;
    let timing = &turn.turn_timing_state;
    let native_kind = match native_name {
        Some("read_file" | "read_tool_output") => Some(NativeOperationKind::Read),
        Some("exec_command") => Some(NativeOperationKind::Command),
        _ => None,
    };
    if let Some(kind) = native_kind {
        let signal = result.as_ref().ok().and_then(|result| result.result.sampling_request_signal());
        // Success often has no model-facing advisory. Use owner settlement;
        // a synthetic cancellation can instead carry its own current history.
        let history = owner_history.or_else(|| {
            result.as_ref().ok()?.operation_history.as_ref().filter(|history| {
                history.pointer("/instance/call_id").and_then(Value::as_str) == Some(call_id)
            })
        }).cloned();
        let receipt = signal.as_ref().and_then(|signal| signal.get("native_read"));
        let staged = native_name == Some("read_file")
            && turn.extension_data.get::<crate::session::turn::ProviderReadOffers>()
                .zip(result.as_ref().ok())
                .zip(receipt)
                .is_some_and(|((offers, result), receipt)| {
                    result.provider_read_offer_eligible && !result.workspace_source_invalidated
                        && exact_read_offer(&result.response(), receipt).is_some_and(|(full, offer)| {
                            let digest = sha2::Sha256::digest(full.as_bytes()).into();
                            let staged = offers.stage(ProviderReadOffer {
                                call_id: call_id.to_owned(), execution_id: execution_id.to_owned(),
                                full, offer, receipt: receipt.clone(), history: history.clone(),
                            });
                            if staged {
                                turn.extension_data
                                    .get_or_init(crate::session::turn::terminal_read_delivery::TerminalReadDelivery::default)
                                    .remember_exact(call_id, digest);
                            }
                            staged
                        })
                });
        if native_name == Some("read_file")
            && let Ok(result) = result
            && result.provider_read_offer_eligible
            && !result.workspace_source_invalidated
            && signal.as_ref().is_some_and(|signal| signal["provider_terminal_read_eligible"] == true)
        {
            turn.extension_data
                .get_or_init(crate::session::turn::terminal_read_delivery::TerminalReadDelivery::default)
                .stage(&result.response());
        }
        if !staged {
            timing.record_native_operation(execution_id, call_id, kind.as_str(), receipt.cloned(), history);
        }
    }
    #[derive(Default)]
    struct OutputMeasurement {
        bytes: u64,
        hasher: Sha256,
    }
    impl std::io::Write for OutputMeasurement {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes += bytes.len() as u64;
            self.hasher.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut rendered = OutputMeasurement::default();
    // The rendered envelope contains a unique call ID. Keep that integrity hash
    // and also fingerprint the output alone for cross-call comparisons.
    let mut body = None;
    let (serialized, projection) = match result {
        Ok(result) => {
            let response = result.response();
            let mut digest = OutputMeasurement::default();
            let written = match &response {
                ResponseInputItem::FunctionCallOutput { output, .. }
                | ResponseInputItem::CustomToolCallOutput { output, .. } => {
                    serde_json::to_writer(&mut digest, &output.body).is_ok()
                }
                ResponseInputItem::McpToolCallOutput { output, .. } => {
                    serde_json::to_writer(&mut digest, output).is_ok()
                }
                _ => false,
            };
            if written {
                body = Some((hex::encode(digest.hasher.finalize()), digest.bytes));
            }
            (serde_json::to_writer(&mut rendered, &response), result.model_projection.as_ref())
        }
        Err(error) => (serde_json::to_writer(&mut rendered, &serde_json::json!({"error":error.to_string()})), None),
    };
    if serialized.is_err() {
        timing.record_tool_output_measurement(call_id, execution_id, serde_json::Value::Null);
        return;
    }
    let rendered_hash = hex::encode(rendered.hasher.finalize());
    let (canonical_hash, original_bytes, truncated) = projection.map_or_else(
        || (rendered_hash.clone(), rendered.bytes, false),
        |projection| (projection.canonical_sha256.clone(), projection.canonical_bytes,
            projection.projection_truncated || projection.omitted_sections > 0),
    );
    // Preserve typed attribution independently of script/outer display, without
    // copying diagnostics, operation handles or arbitrary failure details.
    let failure = match result {
        Ok(result) => result.result.tool_failure(),
        Err(error) => Some(error.failure()),
    };
    let failure = failure.map(|failure| {
        let mut facts = serde_json::json!({
            "code": failure.code,
            "execution_state": failure.execution_state,
            "effects": failure.effects,
            "retry_safe": failure.retry_safe,
        });
        if failure.code == codex_protocol::tool_failure::ToolFailureCode::PermissionDenied
            && let Some(denial) = failure.details.as_ref().and_then(|details| details.get("permission_denial"))
            && let (Some(source), Some(scope)) = (denial["source"].as_str(), denial["scope"].as_str())
            && source.len() <= 64 && scope.len() <= 64
        {
            facts["permission_denial"] = serde_json::json!({"source": source, "scope": scope});
        }
        if let Some(kind) = failure.details.as_ref()
            .and_then(|details| details.get("unavailable"))
            .filter(|tag| tag.is_string())
            .and_then(|tag| crate::tools::registry::ToolUnavailableReason::deserialize(tag).ok())
        {
            facts["unavailable"] = serde_json::json!(kind);
        }
        facts
    });
    let mut measurement = serde_json::json!({
        "byteAccounting":"canonical_and_rendered_v1",
        "contentSha256":canonical_hash, "originalBytes":original_bytes,
        "renderedSha256":rendered_hash, "renderedBytes":rendered.bytes,
        "truncated":truncated,
        "toolFailure":failure,
    });
    if let Some((hash, bytes)) = body {
        measurement["outputBodySha256"] = hash.into();
        measurement["outputBodyJsonBytes"] = bytes.into();
    }
    if native_name == Some("apply_patch")
        && let Ok(result) = result
        && let Some(patch) = result.result.patch_measurement()
    {
        measurement["patch"] = patch;
    }
    timing.record_tool_output_measurement(call_id, execution_id, measurement);
}

impl ModelToolProjection {
    pub(in crate::tools::registry) async fn record_facts(&self, invocation: &ToolInvocation, provider_visible: bool) {
        invocation
            .step_context
            .turn
            .turn_timing_state
            .record_tool_output_projection_facts_async(
                self.canonical_bytes,
                self.canonical_tokens,
                self.model_bytes,
                self.projected_tokens,
                self.artifact_created,
                self.artifact_reused,
                self.projection_truncated,
                self.omitted_sections,
                provider_visible,
            )
            .await;
    }
}

//! Retired command owners can return exact streams without a new execution.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use codex_code_mode_runtime::CellId;
use codex_code_mode_runtime::CodeModeNestedToolCall;
use codex_code_mode_runtime::CodeModeSessionDelegate;
use codex_code_mode_runtime::CodeModeToolKind;
use codex_code_mode_runtime::ExecuteRequest;
use codex_code_mode_runtime::InProcessCodeModeSession;
use codex_code_mode_runtime::NestedCancellation;
use codex_code_mode_runtime::NotificationFuture;
use codex_code_mode_runtime::RuntimeResponse;
use codex_code_mode_runtime::ToolDefinition;
use codex_code_mode_runtime::ToolInvocationFuture;
use codex_protocol::ToolName;
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct CommandOwner;

impl CodeModeSessionDelegate for CommandOwner {
    fn invoke_tool<'a>(
        &'a self,
        invocation: CodeModeNestedToolCall,
        _cancellation: NestedCancellation,
    ) -> ToolInvocationFuture<'a> {
        Box::pin(async move {
            assert_eq!(invocation.tool_name, ToolName::plain("write_stdin"));
            let input = invocation.input.unwrap();
            assert_eq!(input["incarnation"], "original");
            assert_eq!(input["wait_for_output"], false);
            assert_eq!(input["recover_streams"], true);
            let session_id = input["session_id"].as_u64().unwrap();

            let mut receipt = json!({
                "execution_state": "exited",
                "process_exited": true,
                "output_drained": true,
                "exit_code": 0,
                "success": true
            });
            if session_id != 4 {
                receipt["polled_session_id"] = json!(session_id);
                receipt["incarnation"] = json!("original");
                receipt["completion_recovered"] = json!(true);
                receipt["completion_provenance"] = json!({
                    "source": if session_id == 2 { "durable_command_lifecycle" } else { "command_execution_ledger" }
                });
            }
            if session_id != 2 {
                receipt["stdout"] = json!(if session_id == 4 {
                    "尾\r\n"
                } else {
                    "head\r\n尾\r\n"
                });
                receipt["stderr"] = json!("stderr\r\n");
                receipt["streams_complete"] = json!(session_id != 4);
                receipt["stream_chunks_complete"] = json!(true);
                receipt["stream_ranges"] = json!([
                    {"start": match session_id { 3 => 1, 4 => 6, _ => 0 }, "end": 11},
                    {"start": 0, "end": 8}
                ]);
            }
            Ok(receipt)
        })
    }

    fn notify<'a>(
        &'a self,
        _call_id: String,
        _cell_id: CellId,
        _text: String,
        _cancellation_token: CancellationToken,
    ) -> NotificationFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn cell_closed(&self, _cell_id: &CellId) {}
}

#[tokio::test]
async fn command_stream_collection_distinguishes_ledger_and_durable_history() {
    let session = InProcessCodeModeSession::with_delegate(Arc::new(CommandOwner));
    let started = session
        .execute(ExecuteRequest {
            state_path: None,
            tool_call_id: "command-recovery".to_string(),
            enabled_tools: vec![ToolDefinition {
                name: "write_stdin".to_string(),
                tool_name: ToolName::plain("write_stdin"),
                description: "".into(),
                namespace_description: None,
                kind: CodeModeToolKind::Function,
                input_schema: None,
                output_schema: None,
                default_timeout_ms: None,
            }]
            .into(),
            source: r#"
                const launch = session_id => ({
                  session_id, session_capabilities: {polling: true, incarnation: "original"},
                  execution_state: "running", process_exited: false, exit_code: null,
                  stream_chunks_complete: true, stdout: "head\r\n", stderr: "",
                  stream_ranges: [{start: 0, end: 6}, {start: 0, end: 0}],
                });
                const collect = async (id, options) =>
                  await await_command(launch(id), {recover_streams: true, ...options});
                const checkStreams = result => result.streams_complete === true &&
                  result.stream_chunks_complete === true && result.stdout === "head\r\n尾\r\n" &&
                  result.stderr === "stderr\r\n" && result.stream_ranges[0].end === 11 &&
                  result.stream_ranges[1].end === 8 && result.observations.length === 2;
                const rejects = async (id, options, message) => {
                  try { await collect(id, options); } catch (error) {
                    return error.message.includes(message) &&
                      error.evidence?.terminal?.completion_recovered === true;
                  }
                  return false;
                };
                const recovered = await collect(1);
                require_checks({
                  exact_ledger_streams: checkStreams(recovered) &&
                    recovered.terminal.completion_recovered === true &&
                    recovered.terminal.completion_provenance.source === "command_execution_ledger",
                  durable_history_without_streams:
                    await rejects(2, {}, "exact separate command streams"),
                  incomplete_recovered_range:
                    await rejects(3, {}, "exact separate command streams"),
                  ordinary_deltas: checkStreams(await collect(4)),
                  not_fresh: await rejects(1, {expected_exit_code: 0}, "expected exit code"),
                });
            "#
            .to_string(),
            yield_time_ms: Some(30_000),
            max_output_tokens: None,
            default_tool_timeout_ms: None,
        })
        .await
        .unwrap();
    let response = started.initial_response().await.unwrap();
    session.shutdown().await.unwrap();
    assert!(
        matches!(
            response,
            RuntimeResponse::Result {
                error_text: None,
                ..
            }
        ),
        "{response:?}"
    );
}

//! Every command an agent runs through Code Mode ends in an observation. One
//! that closed the session left the agent unable to run anything after it.
#![allow(clippy::unwrap_used)]

use codex_code_mode_runtime::ExecuteRequest;
use codex_code_mode_runtime::InProcessCodeModeSession;
use codex_code_mode_runtime::RuntimeResponse;
use codex_code_mode_runtime::WaitOutcome;
use codex_code_mode_runtime::WaitRequest;

#[tokio::test]
async fn session_runs_more_cells_after_one_is_observed() {
    let session = InProcessCodeModeSession::new();
    for _ in 0..2 {
        let started = session
            .execute(ExecuteRequest {
                state_path: None,
                tool_call_id: "call".to_string(),
                enabled_tools: Vec::new().into(),
                source: "await new Promise(done => setTimeout(done, 300)); text('ran');"
                    .to_string(),
                yield_time_ms: Some(1),
                max_output_tokens: None,
                default_tool_timeout_ms: None,
            })
            .await
            .unwrap();
        let cell_id = started.cell_id.clone();
        let first = started.initial_response().await.unwrap();
        assert!(
            matches!(first, RuntimeResponse::Yielded { .. }),
            "{first:?}"
        );

        // The first wait observes the running cell, the second its kept result.
        for _ in 0..2 {
            let outcome = session
                .wait(WaitRequest {
                    cell_id: cell_id.clone(),
                    yield_time_ms: 30_000,
                    recovery: None,
                })
                .await
                .unwrap();
            assert!(
                matches!(
                    outcome,
                    WaitOutcome::LiveCell(RuntimeResponse::Result {
                        error_text: None,
                        ..
                    })
                ),
                "{outcome:?}"
            );
        }
    }
    session.shutdown().await.unwrap();
}

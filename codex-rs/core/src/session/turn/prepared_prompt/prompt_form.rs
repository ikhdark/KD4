//! Owns which form of a prepared prompt is dispatched: as prepared, or with
//! retained reads projected into it.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::admit_prepared_prompt;
use super::prepared_prompt_admission;
use super::read_offers::choose_provider_read_prompt;
use crate::client_common::Prompt;
use crate::session::session::Session;
use crate::session::turn::terminal_read_delivery;
use crate::session::turn_context::TurnContext;

/// Returns the admitted projection, or `None` when `prompt` was admitted as prepared.
pub(in crate::session::turn) async fn select_admitted_prompt(
    sess: &Session,
    turn_context: &TurnContext,
    prompt: &Prompt,
    cancellation_token: &CancellationToken,
) -> CodexResult<Option<Prompt>> {
    let (read_prompt, computed_admission, terminal_read_projection) = if prompt.tool_calls_disabled {
        let projection = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            result = terminal_read_delivery::project(sess, turn_context, prompt) => result,
        };
        match projection {
            Ok(Some(mut projected)) => {
                let mut admission = prepared_prompt_admission(sess, turn_context, &projected).await;
                if !admission.fits {
                    // Preserve the normal cached schema prefix when it fits. On
                    // this recovery-only fallback the catalog is inert: make
                    // room for the required data, then admit the actual prompt.
                    projected.tools = Arc::new(crate::client_common::ToolSchemaArtifact::default());
                    projected.digests.tools = None;
                    admission = prepared_prompt_admission(sess, turn_context, &projected).await;
                }
                (Some(projected), Some(admission), true)
            }
            Ok(None) => (None, None, false),
            Err(error) => {
                // A snapshot/selector limit is not a verdict on the model's
                // window. Only a complete projection can reach its admission.
                info!(target: "codex_core::session::turn",
                    cause = error.code(),
                    prompt_budget_verdict = "not_evaluated",
                    recovery_route = "stop_before_dispatch",
                    "terminal read recovery refused",
                );
                return Err(CodexErr::RequestBuild(error.message));
            }
        }
    } else {
        let (projected, admission) = choose_provider_read_prompt(sess, turn_context, prompt).await;
        (projected, admission, false)
    };
    admit_prepared_prompt(
        sess, turn_context, read_prompt.as_ref().unwrap_or(prompt), computed_admission, terminal_read_projection,
    ).await?;
    Ok(read_prompt)
}

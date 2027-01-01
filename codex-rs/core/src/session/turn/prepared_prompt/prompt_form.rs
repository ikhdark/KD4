//! Owns which form of a prepared prompt is dispatched: as prepared, or with
//! retained reads projected into it.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use tokio_util::sync::CancellationToken;

use super::admit_prepared_prompt;
use super::prepared_prompt_admission;
use super::read_offers::choose_provider_read_prompt;
use super::unusable_images::ImageUse;
use super::unusable_images::leave_out_images;
use crate::client_common::Prompt;
use crate::session::session::Session;
use crate::session::turn::sampling_attempt::warn_earlier_images_omitted;
use crate::session::turn::terminal_read_delivery;
use crate::session::turn_context::TurnContext;

/// Return the chosen projection (None for the original) and its admitted token estimate.
pub(in crate::session::turn) async fn select_admitted_prompt(
    sess: &Session,
    turn_context: &TurnContext,
    prompt: &Prompt,
    cancellation_token: &CancellationToken,
) -> CodexResult<(Option<Prompt>, i64)> {
    let usable = leave_out_images(sess, turn_context, prompt, ImageUse::Answer);
    if usable.as_ref().is_some_and(|usable| usable.for_text_model) {
        warn_earlier_images_omitted(sess, turn_context).await;
    }
    let prompt = usable.as_ref().map_or(prompt, |usable| &usable.prompt);
    let (read_prompt, computed_admission, terminal_read_projection) = if prompt.tool_calls_disabled {
        let projection = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            result = terminal_read_delivery::project(sess, turn_context, prompt) => result,
        };
        match projection {
            Some(mut projected) => {
                let mut admission = prepared_prompt_admission(sess, turn_context, &projected).await;
                if !admission.fits {
                    // Preserve the normal cached schema prefix when it fits. On
                    // this recovery-only fallback the catalog is inert: make
                    // room for the required data, then admit the actual prompt.
                    projected.tools = Arc::new(crate::client_common::ToolSchemaArtifact::default());
                    admission = prepared_prompt_admission(sess, turn_context, &projected).await;
                }
                (Some(projected), Some(admission), true)
            }
            None => (None, None, false),

        }
    } else {
        let (projected, admission) = choose_provider_read_prompt(sess, turn_context, prompt).await;
        (projected, admission, false)
    };
    let tokens = admit_prepared_prompt(
        sess, turn_context, read_prompt.as_ref().unwrap_or(prompt), computed_admission, terminal_read_projection,
    ).await?;
    Ok((read_prompt.or(usable.map(|usable| usable.prompt)), tokens))
}

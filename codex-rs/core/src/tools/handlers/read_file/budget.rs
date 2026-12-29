//! Owns how much of a file one read may deliver.

use crate::tools::command_output_artifact::RECOVERY_AGGREGATE_TOKEN_CEILING;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::handlers::read_file::acquisition::SourceOwner;
use std::sync::Arc;

// Path-only reads are previews, not an implicit request to fill the context.
// Sized so typical source and docs files arrive whole: six 2026-10-28
// sessions cut 40 previews at 2,000 tokens (29 were files under 16 KiB) and
// each recovery read cost a model round trip. Still bounded by the cell.
pub(super) const DEFAULT_FILE_READ_TOKEN_CEILING: usize = 8_000;

// The former fixed preview: small cell budgets never shrink a script preview.
pub(super) const MIN_FILE_READ_PREVIEW_TOKENS: usize = 2_000;

/// Who one read is for and how many tokens it may select.
#[derive(Clone, Copy)]
pub(super) struct ReadBudget {
    pub(super) script_consumer: bool,
    pub(super) explicit_selection: bool,
    pub(super) token_ceiling: usize,
    /// A path-only read: a preview, not a request for the whole file.
    pub(super) default_preview: bool,
    pub(super) selection_ceiling: usize,
}

pub(super) async fn choose_budget(
    invocation: &ToolInvocation,
    script_consumer: bool,
    turn: &Arc<crate::TurnContext>,
    owner: SourceOwner,
    explicit_selection: bool,
) -> ReadBudget {
    let output_budget = match &invocation.source {
        ToolCallSource::CodeMode { cell_id, .. } => invocation
            .session
            .services
            .code_mode_service
            .output_budget(cell_id),
        _ => {
            let policy: codex_protocol::protocol::TruncationPolicy =
                turn.model_info.truncation_policy.into();
            Some(invocation.step_context.model_output_token_limit(
                &invocation.session,
                policy.token_budget(),
            ).await)
        }
    }
    .unwrap_or(RECOVERY_AGGREGATE_TOKEN_CEILING);
    // Tiny/zero projections must not disable data processing inside JS.
    // Reserve space for file metadata, page handles, and the exec wrapper.
    let token_ceiling = if script_consumer {
        output_budget.max(2_000).saturating_sub(1_000)
    } else {
        output_budget.saturating_sub(256)
    }
    .min(RECOVERY_AGGREGATE_TOKEN_CEILING.saturating_sub(1_000));
    let default_preview = !explicit_selection && owner == SourceOwner::Workspace;
    let selection_ceiling = if default_preview {
        if script_consumer {
            token_ceiling
                .clamp(MIN_FILE_READ_PREVIEW_TOKENS, DEFAULT_FILE_READ_TOKEN_CEILING)
        } else {
            token_ceiling.min(DEFAULT_FILE_READ_TOKEN_CEILING)
        }
    } else {
        token_ceiling
    };
    ReadBudget { script_consumer, explicit_selection, token_ceiling, default_preview, selection_ceiling }
}

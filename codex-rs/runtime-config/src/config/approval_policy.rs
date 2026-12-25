//! Owns the approval policy when none was chosen explicitly.

use codex_config::ConstrainedWithSource;
use codex_config::config_toml::ConfigToml;
use codex_config::config_toml::ProjectConfig;
use codex_protocol::protocol::AskForApproval;

pub(super) fn decide_approval_policy(
    cfg: &ConfigToml,
    constrained_approval_policy: &ConstrainedWithSource<AskForApproval>,
    approval_policy_override: Option<AskForApproval>,
    headless_approval_policy: Option<AskForApproval>,
    active_project: &ProjectConfig,
) -> AskForApproval {
    let effective_approval_policy_override = approval_policy_override.or(headless_approval_policy);
    let approval_policy_was_explicit =
    effective_approval_policy_override.is_some() || cfg.approval_policy.is_some();
    let mut approval_policy = effective_approval_policy_override
    .or(cfg.approval_policy)
    .unwrap_or_else(|| {
        if active_project.is_trusted() {
            AskForApproval::OnRequest
        } else if active_project.is_untrusted() {
            AskForApproval::UnlessTrusted
        } else {
            AskForApproval::default()
        }
    });
    if !approval_policy_was_explicit
    && let Err(err) = constrained_approval_policy.can_set(&approval_policy)
            {
    tracing::warn!(target: "codex_core::config",
        error = %err,
        "default approval policy is disallowed by requirements; falling back to required default"
    );
    approval_policy = constrained_approval_policy.value();
            }
    approval_policy
}

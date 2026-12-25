mod amendments;
mod loading;

pub use loading::check_execpolicy_for_warnings;
pub use loading::format_exec_policy_error_with_source;
pub use loading::load_exec_policy;

use amendments::approval_prefix_is_broad;
use amendments::derive_heuristic_amendment;

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;

use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigLayerStackOrdering;
use codex_execpolicy::AmendError;
use codex_execpolicy::Decision;
use codex_execpolicy::Error as ExecPolicyRuleError;
use codex_execpolicy::MatchOptions;
use codex_execpolicy::Policy;
use codex_execpolicy::blocking_append_allow_prefix_rule;
use codex_protocol::approvals::ExecPolicyAmendment;
use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::protocol::AskForApproval;
use codex_shell_command::is_dangerous_command::command_might_be_dangerous;
use codex_shell_command::is_dangerous_command::direct_argv_might_be_dangerous;
use codex_shell_command::is_safe_command::is_known_safe_command_in_state;
use codex_shell_command::is_safe_command::is_known_safe_direct_argv_in_state;
use thiserror::Error;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tracing::instrument;

use crate::config::Config;
use codex_protocol::models::SandboxPermissions;
use crate::tools::sandboxing::ApprovalPrompt;
use crate::tools::sandboxing::ExecApprovalRequirement;
use codex_utils_absolute_path::AbsolutePathBuf;
use shlex::try_join as shlex_try_join;

const RULES_DIR_NAME: &str = "rules";
const RULE_EXTENSION: &str = "rules";
const DEFAULT_POLICY_FILE: &str = "default.rules";
/// Describes which unmatched-command heuristics should classify the command
/// words being evaluated by exec-policy.
///
/// The command tokens may be the original argv or the words lowered from
/// a harness-owned PowerShell 7 wrapper. Direct
/// argv must remain distinct because shell-looking executable names do not
/// establish that Codex owns the wrapper or that its inner script is what the
/// selected executable will run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExecPolicyCommandOrigin {
    /// Use the generic unmatched-command heuristics.
    Generic,

    /// The command came from structured direct argv and must be classified
    /// without unwrapping a shell-looking executable.
    DirectArgv,

    /// The command words came from the `-Command` body of a top-level
    /// PowerShell wrapper, so use PowerShell-specific unmatched-command
    /// heuristics for the lowered words.
    PowerShell,
}

#[derive(Clone, Copy)]
pub(crate) struct UnmatchedCommandContext<'a> {
    pub(crate) approval_policy: AskForApproval,
    pub(crate) permission_profile: &'a PermissionProfile,
    managed_without_backend: bool,
    pub(crate) sandbox_permissions: SandboxPermissions,
    pub(crate) command_origin: ExecPolicyCommandOrigin,
    pub(crate) execution_context: Option<(&'a Path, &'a HashMap<String, String>)>,
}

impl UnmatchedCommandContext<'_> {
    fn needs_readonly_heuristics(self) -> bool {
        self.approval_policy == AskForApproval::UnlessTrusted || self.managed_without_backend
    }
}

#[derive(Debug, Eq, PartialEq)]
struct ExecPolicyCommands {
    commands: Vec<Vec<String>>,
    command_origin: ExecPolicyCommandOrigin,
}

pub(crate) fn child_uses_parent_exec_policy(parent_config: &Config, child_config: &Config) -> bool {
    exec_policy_config_folders(&parent_config.config_layer_stack)
        == exec_policy_config_folders(&child_config.config_layer_stack)
        && parent_config.config_layer_stack.requirements().exec_policy
            == child_config.config_layer_stack.requirements().exec_policy
}

fn exec_policy_config_folders(config_stack: &ConfigLayerStack) -> Vec<AbsolutePathBuf> {
    config_stack
        .get_layers(
            ConfigLayerStackOrdering::LowestPrecedenceFirst,
            /*include_disabled*/ true,
        )
        .into_iter()
        .filter(|layer| {
            // Ignore-user-config disables config.toml, not its rules.
            (!layer.is_disabled() || matches!(layer.name, ConfigLayerSource::User { .. }))
                && !(config_stack.ignore_user_and_project_exec_policy_rules()
                    && matches!(layer.name, ConfigLayerSource::User { .. } | ConfigLayerSource::Project { .. }))
        })
        .filter_map(codex_config::ConfigLayerEntry::config_folder)
        .collect()
}

#[derive(Debug, Error)]
pub enum ExecPolicyError {
    #[error("network rules require the removed managed network proxy; refusing to run without enforcement")]
    UnsupportedNetworkRules,
    #[error("failed to read rules files from {dir}: {source}")]
    ReadDir {
        dir: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to read rules file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse rules file {path}: {source}")]
    ParsePolicy {
        path: String,
        source: codex_execpolicy::Error,
    },
}

#[derive(Debug, Error)]
pub enum ExecPolicyUpdateError {
    #[error("failed to update rules file {path}: {source}")]
    AppendRule { path: PathBuf, source: AmendError },

    #[error("failed to join blocking rules update task: {source}")]
    JoinBlockingTask { source: tokio::task::JoinError },

    #[error("failed to update in-memory rules: {source}")]
    AddRule {
        #[from]
        source: ExecPolicyRuleError,
    },
}

pub(crate) struct ExecPolicyManager {
    policy: Arc<ArcSwap<Policy>>,
    update_lock: Arc<Semaphore>,
}

pub(crate) struct ExecApprovalRequest<'a> {
    pub(crate) command: &'a [String],
    /// Optional semantically equivalent command used only for policy parsing.
    /// This keeps encoded shell payloads executable without hiding their plain
    /// command shape from safety and approval rules.
    pub(crate) command_for_safety: Option<&'a [String]>,
    pub(crate) execution_context: Option<(&'a Path, &'a HashMap<String, String>)>,
    pub(crate) approval_policy: AskForApproval,
    pub(crate) permission_profile: PermissionProfile,
    pub(crate) windows_sandbox_level: WindowsSandboxLevel,
    pub(crate) sandbox_permissions: SandboxPermissions,
    pub(crate) prefix_rule: Option<Vec<String>>,
}

impl ExecPolicyManager {
    pub(crate) fn new(policy: Arc<Policy>) -> Self {
        Self {
            policy: Arc::new(ArcSwap::from(policy)),
            update_lock: Arc::new(Semaphore::new(/*permits*/ 1)),
        }
    }

    #[instrument(level = "info", skip_all)]
    pub(crate) async fn load(config_stack: &ConfigLayerStack) -> Result<Self, ExecPolicyError> {
        let policy = load_exec_policy(config_stack).await?;
        Ok(Self::new(Arc::new(policy)))
    }

    pub(crate) fn current(&self) -> Arc<Policy> {
        self.policy.load_full()
    }

    pub(crate) async fn create_exec_approval_requirement_for_command(
        &self,
        req: ExecApprovalRequest<'_>,
    ) -> ExecApprovalRequirement {
        self.create_exec_approval_requirement(req, /*shell_wrapper_is_owned*/ true)
            .await
    }

    pub(crate) async fn create_exec_approval_requirement_for_direct_argv(
        &self,
        req: ExecApprovalRequest<'_>,
    ) -> ExecApprovalRequirement {
        self.create_exec_approval_requirement(req, /*shell_wrapper_is_owned*/ false)
            .await
    }

    async fn create_exec_approval_requirement(
        &self,
        req: ExecApprovalRequest<'_>,
        shell_wrapper_is_owned: bool,
    ) -> ExecApprovalRequirement {
        let ExecApprovalRequest {
            command,
            command_for_safety,
            execution_context,
            approval_policy,
            permission_profile,
            windows_sandbox_level,
            sandbox_permissions,
            prefix_rule,
        } = req;
        let command = command.to_vec();
        let command_for_safety = command_for_safety.map(<[String]>::to_vec);
        let execution_context = execution_context.map(|(cwd, env)| (cwd.to_path_buf(), env.clone()));
        let exec_policy = self.current();
        // PowerShell parsing can start a host and synchronously wait for its response.
        // Keep fallback safety parsing and executable resolution in the same worker.
        spawn_blocking(move || {
            Self::classify_exec_approval_requirement(
                exec_policy,
                ExecApprovalRequest {
                    command: &command,
                    command_for_safety: command_for_safety.as_deref(),
                    execution_context: execution_context
                        .as_ref()
                        .map(|(cwd, env)| (cwd.as_path(), env)),
                    approval_policy,
                    permission_profile,
                    windows_sandbox_level,
                    sandbox_permissions,
                    prefix_rule,
                },
                shell_wrapper_is_owned,
            )
        })
        .await
        .unwrap_or_else(|error| ExecApprovalRequirement::ClassificationFailed {
            reason: format!("exec approval classification failed: {error}"),
        })
    }

    fn classify_exec_approval_requirement(
        exec_policy: Arc<Policy>,
        req: ExecApprovalRequest<'_>,
        shell_wrapper_is_owned: bool,
    ) -> ExecApprovalRequirement {
        let ExecApprovalRequest {
            command,
            command_for_safety,
            execution_context,
            approval_policy,
            permission_profile,
            windows_sandbox_level,
            sandbox_permissions,
            prefix_rule,
        } = req;
        let policy_command = if shell_wrapper_is_owned {
            command_for_safety.unwrap_or(command)
        } else {
            command
        };
        let ExecPolicyCommands {
            commands,
            command_origin,
        } = if shell_wrapper_is_owned {
            commands_for_exec_policy(policy_command)
        } else {
            ExecPolicyCommands {
                commands: vec![policy_command.to_vec()],
                command_origin: ExecPolicyCommandOrigin::DirectArgv,
            }
        };
        let mut unmatched = UnmatchedCommandContext {
            approval_policy,
            permission_profile: &permission_profile,
            // A managed filesystem policy without an enforcing backend is not protection.
            managed_without_backend: windows_sandbox_level == WindowsSandboxLevel::Disabled
                && profile_has_managed_filesystem_restrictions(&permission_profile),
            sandbox_permissions,
            command_origin,
            execution_context,
        };
        if unmatched.needs_readonly_heuristics() && command_origin == ExecPolicyCommandOrigin::PowerShell {
            unmatched.execution_context = execution_context.filter(|(cwd, env)| {
                policy_command.first().is_some_and(|shell| {
                    codex_shell_command::powershell::is_trusted_powershell_executable_in_state(
                        shell, cwd, env,
                    )
                })
            });
        }
        let exec_policy_fallback = |cmd: &[String]| render_decision_for_unmatched_command(cmd, unmatched);
        let match_options = MatchOptions {
            resolve_host_executables: true,
        };
        let evaluation = exec_policy.check_multiple_with_options(
            commands.iter(),
            &exec_policy_fallback,
            &match_options,
        );

        let policy_rule = evaluation.decisive_prefix();
        let proposed_amendment = || {
            // A rule driving the decision cannot be overridden by a new allow.
            // For mixed allows, retain the existing no-amendment behavior.
            if policy_rule.is_some() {
                return None;
            }
            derive_heuristic_amendment(
                &evaluation,
                prefix_rule.as_deref(),
                exec_policy.as_ref(),
                &commands,
                &exec_policy_fallback,
                &match_options,
            )
            .filter(|amendment| {
                // A dangerous segment anywhere in the command prevents reuse.
                !approval_prefix_is_broad(&amendment.command)
                    && !commands
                        .iter()
                        .any(|command| policy_command_might_be_dangerous(command, command_origin))
            })
        };

        match evaluation.decision {
            Decision::Forbidden => ExecApprovalRequirement::Forbidden {
                reason: derive_forbidden_reason(policy_command, policy_rule),
                source: "exec_policy",
            },
            Decision::Prompt => {
                // A policy prompt takes precedence over simultaneous heuristic prompts.
                let prompt = if policy_rule.is_some() {
                    ApprovalPrompt::Rule
                } else {
                    ApprovalPrompt::Sandbox
                };
                match prompt.rejection_reason(approval_policy) {
                    Some(reason) => ExecApprovalRequirement::Forbidden {
                        reason: reason.to_string(),
                        source: "approval_policy",
                    },
                    None => ExecApprovalRequirement::NeedsApproval {
                        reason: policy_rule.map(|(_, justification)| {
                            derive_prompt_reason(policy_command, justification)
                        }),
                        proposed_execpolicy_amendment: proposed_amendment(),
                    },
                }
            }
            Decision::Allow => ExecApprovalRequirement::Skip {
                bypass_sandbox: evaluation.is_explicitly_allowed(),
                proposed_execpolicy_amendment: proposed_amendment(),
            },
        }
    }

    pub(crate) async fn append_amendment_and_update(
        &self,
        codex_home: &Path,
        amendment: &ExecPolicyAmendment,
    ) -> Result<(), ExecPolicyUpdateError> {
        if approval_prefix_is_broad(&amendment.command) {
            return Err(ExecPolicyUpdateError::AddRule {
                source: ExecPolicyRuleError::InvalidRule(
                    "approval prefix does not identify a fixed command or script".to_string(),
                ),
            });
        }
        let update_guard = Arc::clone(&self.update_lock)
            .acquire_owned()
            .await
            .map_err(|_| ExecPolicyUpdateError::AddRule {
                source: ExecPolicyRuleError::InvalidRule(
                    "exec policy update semaphore closed".to_string(),
                ),
            })?;
        let policy_path = default_policy_path(codex_home);
        let prefix = amendment.command.clone();
        let policy = Arc::clone(&self.policy);
        // The disk writer also owns the live publication and its permit.
        // Canceling the waiter cannot leave a persisted rule unpublished.
        spawn_blocking(move || {
            let _update_guard = update_guard;
            let current_policy = policy.load_full();
            let match_options = MatchOptions {
                resolve_host_executables: true,
            };
            let existing_evaluation = current_policy.check_with_options(
                &prefix,
                &|_| Decision::Forbidden,
                &match_options,
            );
            let updated_policy = if existing_evaluation.is_explicitly_allowed() {
                None
            } else {
                let mut updated = current_policy.as_ref().clone();
                updated.add_prefix_rule(&prefix, Decision::Allow)?;
                Some(updated)
            };
            let saved = blocking_append_allow_prefix_rule(&policy_path, &prefix);
            // Directory sync can fail after rename. Reconcile the live policy
            // with the bytes already published, but still report uncertainty.
            if saved.as_ref().err().is_none_or(codex_execpolicy::AmendError::publication_may_have_occurred)
                && let Some(updated_policy) = updated_policy
            {
                policy.store(Arc::new(updated_policy));
            }
            saved.map_err(|source| ExecPolicyUpdateError::AppendRule { path: policy_path, source })
        })
        .await
        .map_err(|source| ExecPolicyUpdateError::JoinBlockingTask { source })?
    }
}

impl Default for ExecPolicyManager {
    fn default() -> Self {
        Self::new(Arc::new(Policy::empty()))
    }
}

fn policy_command_might_be_dangerous(command: &[String], origin: ExecPolicyCommandOrigin) -> bool {
    match origin {
        ExecPolicyCommandOrigin::Generic => command_might_be_dangerous(command),
        ExecPolicyCommandOrigin::DirectArgv => direct_argv_might_be_dangerous(command),
        ExecPolicyCommandOrigin::PowerShell => {
            codex_shell_command::is_dangerous_command::is_dangerous_powershell_words(command)
        }
    }
}

/// If a command is not matched by any execpolicy rule, derive a [`Decision`].
pub(crate) fn render_decision_for_unmatched_command(
    command: &[String],
    context: UnmatchedCommandContext<'_>,
) -> Decision {
    let UnmatchedCommandContext {
        approval_policy,
        permission_profile,
        managed_without_backend,
        sandbox_permissions,
        command_origin,
        execution_context,
    } = context;
    let file_system_sandbox_policy = permission_profile.file_system_sandbox_policy();
    if context.needs_readonly_heuristics()
        && execution_context.is_some_and(|(cwd, env)| match command_origin {
            ExecPolicyCommandOrigin::Generic => is_known_safe_command_in_state(command, cwd, env),
            ExecPolicyCommandOrigin::DirectArgv => is_known_safe_direct_argv_in_state(command, cwd, env),
            ExecPolicyCommandOrigin::PowerShell => {
                codex_shell_command::is_safe_command::is_safe_powershell_words_in_state(command, cwd, env)
            }
        })
    {
        return Decision::Allow;
    }

    // If the command is flagged as dangerous or we have no sandbox protection,
    // we should never allow it to run without approval.
    //
    // We prefer to prompt the user rather than outright forbid the command,
    // but if the user has explicitly disabled prompts, we must
    // forbid the command.
    if policy_command_might_be_dangerous(command, command_origin) || managed_without_backend {
        return match approval_policy {
            AskForApproval::Never => {
                let sandbox_is_explicitly_disabled = matches!(
                    permission_profile,
                    PermissionProfile::Disabled | PermissionProfile::External { .. }
                );
                if sandbox_is_explicitly_disabled {
                    // If the sandbox is explicitly disabled, we should allow the command to run
                    Decision::Allow
                } else {
                    Decision::Forbidden
                }
            }
            AskForApproval::OnRequest
            | AskForApproval::UnlessTrusted
            | AskForApproval::Granular(_) => Decision::Prompt,
        };
    }

    match approval_policy {
        AskForApproval::Never => {
            // We allow the command to run, relying on the sandbox for
            // protection.
            Decision::Allow
        }
        AskForApproval::UnlessTrusted => {
            // We already checked the unmatched-command safelist and it
            // returned false, so we must prompt.
            Decision::Prompt
        }
        // Granular controls whether the resulting prompt may be shown, not classification.
        AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            match file_system_sandbox_policy.kind {
                FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => {
                    Decision::Allow
                }
                FileSystemSandboxKind::Restricted => {
                    if sandbox_permissions.requests_sandbox_override() {
                        Decision::Prompt
                    } else {
                        Decision::Allow
                    }
                }
            }
        }
    }
}

pub(crate) fn profile_has_managed_filesystem_restrictions(permission_profile: &PermissionProfile) -> bool {
    let file_system_sandbox_policy = permission_profile.file_system_sandbox_policy();
    matches!(permission_profile, PermissionProfile::Managed { .. })
        && matches!(
            file_system_sandbox_policy.kind,
            FileSystemSandboxKind::Restricted
        )
        && !file_system_sandbox_policy.has_full_disk_write_access()
}

fn default_policy_path(codex_home: &Path) -> PathBuf {
    codex_home.join(RULES_DIR_NAME).join(DEFAULT_POLICY_FILE)
}

fn commands_for_exec_policy(command: &[String]) -> ExecPolicyCommands {
    if let Some(commands) =
        codex_shell_command::powershell::parse_noprofile_powershell_command_into_plain_commands(
            command,
        )
        && !commands.is_empty()
    {
        return ExecPolicyCommands {
            commands,
            command_origin: ExecPolicyCommandOrigin::PowerShell,
        };
    }

    ExecPolicyCommands {
        commands: vec![command.to_vec()],
        command_origin: ExecPolicyCommandOrigin::Generic,
    }
}

fn derive_prompt_reason(command_args: &[String], justification: Option<&str>) -> String {
    let command = render_shlex_command(command_args);
    match justification {
        Some(justification) => format!("`{command}` requires approval: {justification}"),
        None => format!("`{command}` requires approval by policy"),
    }
}

fn render_shlex_command(args: &[String]) -> String {
    shlex_try_join(args.iter().map(String::as_str))
        .unwrap_or_else(|_| format!("argv {args:?} (cannot be represented as a shell command)"))
}

/// Derive a string explaining why the command was forbidden. If `justification`
/// is set by the user, this can contain instructions with recommended
/// alternatives, for example.
fn derive_forbidden_reason(
    command_args: &[String],
    policy_rule: Option<(&[String], Option<&str>)>,
) -> String {
    let command = render_shlex_command(command_args);
    match policy_rule {
        Some((_, Some(justification))) => {
            format!("`{command}` rejected: {justification}")
        }
        Some((matched_prefix, None)) => {
            let prefix = render_shlex_command(matched_prefix);
            format!("`{command}` rejected: policy forbids commands starting with `{prefix}`")
        }
        None => format!("`{command}` rejected: blocked by policy"),
    }
}

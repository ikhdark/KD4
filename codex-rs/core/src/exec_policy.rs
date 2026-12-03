use std::collections::HashMap;
use std::io::ErrorKind;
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
use codex_execpolicy::Evaluation;
use codex_execpolicy::MatchOptions;
use codex_execpolicy::Policy;
use codex_execpolicy::PolicyParser;
use codex_execpolicy::RuleMatch;
use codex_execpolicy::blocking_append_allow_prefix_rule;
use codex_execpolicy::read_policy_file;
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
use tokio::fs;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;
use tracing::instrument;

use crate::config::Config;
use crate::sandboxing::SandboxPermissions;
use crate::tools::sandboxing::ExecApprovalRequirement;
use codex_shell_command::bash::parse_shell_lc_plain_commands;
use codex_shell_command::bash::parse_shell_lc_single_command_prefix;
use codex_utils_absolute_path::AbsolutePathBuf;
use shlex::try_join as shlex_try_join;

const PROMPT_CONFLICT_REASON: &str =
    "approval required by policy, but AskForApproval is set to Never";
const REJECT_SANDBOX_APPROVAL_REASON: &str =
    "approval required by policy, but AskForApproval::Granular.sandbox_approval is false";
const REJECT_RULES_APPROVAL_REASON: &str =
    "approval required by policy rule, but AskForApproval::Granular.rules is false";
const RULES_DIR_NAME: &str = "rules";
const RULE_EXTENSION: &str = "rules";
const DEFAULT_POLICY_FILE: &str = "default.rules";
static BANNED_PREFIX_SUGGESTIONS: &[&[&str]] = &[
    &["python3"],
    &["python3", "-"],
    &["python3", "-c"],
    &["python"],
    &["python", "-"],
    &["python", "-c"],
    &["py"],
    &["py", "-3"],
    &["pythonw"],
    &["pyw"],
    &["pypy"],
    &["pypy3"],
    &["git"],
    &["bash"],
    &["bash", "-lc"],
    &["sh"],
    &["sh", "-c"],
    &["sh", "-lc"],
    &["zsh"],
    &["zsh", "-lc"],
    &["/bin/zsh"],
    &["/bin/zsh", "-lc"],
    &["/bin/bash"],
    &["/bin/bash", "-lc"],
    &["pwsh"],
    &["pwsh", "-Command"],
    &["pwsh", "-c"],
    &["powershell"],
    &["powershell", "-Command"],
    &["powershell", "-c"],
    &["powershell.exe"],
    &["powershell.exe", "-Command"],
    &["powershell.exe", "-c"],
    &["env"],
    &["sudo"],
    &["node"],
    &["node", "-e"],
    &["perl"],
    &["perl", "-e"],
    &["ruby"],
    &["ruby", "-e"],
    &["php"],
    &["php", "-r"],
    &["lua"],
    &["lua", "-e"],
    &["osascript"],
    &["deno"],
    &["deno", "run"],
    &["deno", "eval"],
    &["bun"],
    &["bun", "run"],
    &["bun", "-e"],
    &["bun", "--eval"],
    &["uv"],
    &["uv", "run"],
    &["uv", "tool", "run"],
    &["uvx"],
    &["pipx"],
    &["pipx", "run"],
    &["julia"],
    &["julia", "-e"],
    &["Rscript"],
    &["Rscript", "-e"],
    &["go"],
    &["go", "run"],
    &["awk"],
    &["gawk"],
    &["mawk"],
    &["tclsh"],
    &["dotnet"],
    &["dotnet", "run"],
    &["dotnet", "exec"],
    &["cmd"],
    &["cmd", "/c"],
    &["cmd", "/C"],
    &["mshta"],
    &["rundll32"],
    &["regsvr32"],
    &["wscript"],
    &["cscript"],
    &["msbuild"],
    &["installutil"],
    &["wsl"],
    &["wsl", "-e"],
    &["wsl", "--exec"],
];

/// Describes which unmatched-command heuristics should classify the command
/// words being evaluated by exec-policy.
///
/// The command tokens may be the original argv or a shell-specific lowering of
/// a wrapper such as `bash -lc ...` or `powershell.exe -Command ...`. Direct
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
    pub(crate) windows_sandbox_level: WindowsSandboxLevel,
    pub(crate) sandbox_permissions: SandboxPermissions,
    pub(crate) used_complex_parsing: bool,
    pub(crate) command_origin: ExecPolicyCommandOrigin,
    pub(crate) execution_context: Option<(&'a Path, &'a HashMap<String, String>)>,
}

#[derive(Debug, Eq, PartialEq)]
struct ExecPolicyCommands {
    commands: Vec<Vec<String>>,
    used_complex_parsing: bool,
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

fn is_policy_match(rule_match: &RuleMatch) -> bool {
    match rule_match {
        RuleMatch::PrefixRuleMatch { .. } => true,
        RuleMatch::HeuristicsRuleMatch { .. } => false,
    }
}

/// Returns a rejection reason when `approval_policy` disallows surfacing the
/// current prompt to the user.
///
/// `prompt_is_rule` distinguishes policy-rule prompts from sandbox/escalation
/// prompts so granular `rules` and `sandbox_approval` settings are honored
/// independently. When both are present, policy-rule prompts take precedence.
pub(crate) fn prompt_is_rejected_by_policy(
    approval_policy: AskForApproval,
    prompt_is_rule: bool,
) -> Option<&'static str> {
    match approval_policy {
        AskForApproval::Never => Some(PROMPT_CONFLICT_REASON),
        AskForApproval::OnRequest => None,
        AskForApproval::UnlessTrusted => None,
        AskForApproval::Granular(granular_config) => {
            if prompt_is_rule {
                if !granular_config.allows_rules_approval() {
                    Some(REJECT_RULES_APPROVAL_REASON)
                } else {
                    None
                }
            } else if !granular_config.allows_sandbox_approval() {
                Some(REJECT_SANDBOX_APPROVAL_REASON)
            } else {
                None
            }
        }
    }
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
            used_complex_parsing,
            command_origin,
        } = if shell_wrapper_is_owned {
            commands_for_exec_policy(policy_command)
        } else {
            ExecPolicyCommands {
                commands: vec![policy_command.to_vec()],
                used_complex_parsing: false,
                command_origin: ExecPolicyCommandOrigin::DirectArgv,
            }
        };
        // Keep heredoc prefix parsing for rule evaluation so existing
        // allow/prompt/forbidden rules still apply, but avoid auto-derived
        // amendments when only the heredoc fallback parser matched.
        let auto_amendment_allowed = !used_complex_parsing;
        let readonly_heuristics_needed = approval_policy == AskForApproval::UnlessTrusted
            || (windows_sandbox_level == WindowsSandboxLevel::Disabled
                && profile_has_managed_filesystem_restrictions(&permission_profile));
        let execution_context = execution_context.filter(|(cwd, env)| {
            if !readonly_heuristics_needed || used_complex_parsing {
                return true;
            }
            if command_origin == ExecPolicyCommandOrigin::PowerShell {
                return policy_command.first().is_some_and(|shell| {
                    codex_shell_command::powershell::is_trusted_powershell_executable_in_state(
                        shell, cwd, env,
                    )
                });
            }
            if shell_wrapper_is_owned && parse_shell_lc_plain_commands(policy_command).is_some() {
                return policy_command.first().is_some_and(|shell| {
                    codex_shell_command::powershell::is_trusted_native_executable_in_state(
                        shell, cwd, env,
                    )
                });
            }
            true
        });
        let exec_policy_fallback = |cmd: &[String]| {
            render_decision_for_unmatched_command(
                cmd,
                UnmatchedCommandContext {
                    approval_policy,
                    permission_profile: &permission_profile,
                    windows_sandbox_level,
                    sandbox_permissions,
                    used_complex_parsing,
                    command_origin,
                    execution_context,
                },
            )
        };
        let match_options = MatchOptions {
            resolve_host_executables: true,
        };
        let evaluation = exec_policy.check_multiple_with_options(
            commands.iter(),
            &exec_policy_fallback,
            &match_options,
        );

        let requested_amendment = if auto_amendment_allowed {
            derive_requested_execpolicy_amendment_from_prefix_rule(
                prefix_rule.as_ref(),
                &evaluation.matched_rules,
                exec_policy.as_ref(),
                &commands,
                &exec_policy_fallback,
                &match_options,
            )
        } else {
            None
        };

        // A dangerous command may be approved for this invocation, but it must
        // not seed a reusable allow rule. Check every segment, not just the one
        // that supplied the candidate prefix.
        let can_reuse_approval = |amendment: &ExecPolicyAmendment| {
            !approval_prefix_is_broad(&amendment.command)
                && !commands
                    .iter()
                    .any(|command| policy_command_might_be_dangerous(command, command_origin))
        };

        match evaluation.decision {
            Decision::Forbidden => ExecApprovalRequirement::Forbidden {
                reason: derive_forbidden_reason(policy_command, &evaluation),
                source: "exec_policy",
            },
            Decision::Prompt => {
                let prompt_is_rule = evaluation.matched_rules.iter().any(|rule_match| {
                    is_policy_match(rule_match) && rule_match.decision() == Decision::Prompt
                });
                match prompt_is_rejected_by_policy(approval_policy, prompt_is_rule) {
                    Some(reason) => ExecApprovalRequirement::Forbidden {
                        reason: reason.to_string(),
                        source: "approval_policy",
                    },
                    None => ExecApprovalRequirement::NeedsApproval {
                        reason: derive_prompt_reason(policy_command, &evaluation),
                        proposed_execpolicy_amendment: requested_amendment
                            .or_else(|| {
                                if auto_amendment_allowed {
                                    try_derive_execpolicy_amendment_for_prompt_rules(
                                        &evaluation.matched_rules,
                                    )
                                } else {
                                    None
                                }
                            })
                            .filter(can_reuse_approval),
                    },
                }
            }
            Decision::Allow => ExecApprovalRequirement::Skip {
                // Bypass sandbox only when every parsed command segment is
                // explicitly allowed by execpolicy.
                bypass_sandbox: commands.iter().all(|command| {
                    exec_policy
                        .matches_for_command_with_options(
                            command,
                            /*heuristics_fallback*/ None,
                            &match_options,
                        )
                        .iter()
                        .any(|rule_match| {
                            is_policy_match(rule_match) && rule_match.decision() == Decision::Allow
                        })
                }),
                proposed_execpolicy_amendment: if auto_amendment_allowed {
                    try_derive_execpolicy_amendment_for_allow_rules(&evaluation.matched_rules)
                        .filter(can_reuse_approval)
                } else {
                    None
                },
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
            let existing_evaluation = current_policy.check_multiple_with_options(
                [&prefix],
                &|_| Decision::Forbidden,
                &match_options,
            );
            let already_allowed = existing_evaluation.decision == Decision::Allow
                && existing_evaluation.matched_rules.iter().any(|rule_match| {
                    is_policy_match(rule_match) && rule_match.decision() == Decision::Allow
                });
            let updated_policy = if already_allowed {
                None
            } else {
                let mut updated = current_policy.as_ref().clone();
                updated.add_prefix_rule(&prefix, Decision::Allow)?;
                Some(updated)
            };
            let saved = blocking_append_allow_prefix_rule(&policy_path, &prefix);
            // Directory sync can fail after rename. Reconcile the live policy
            // with the bytes already published, but still report uncertainty.
            if saved.as_ref().err().is_none_or(|error| error.publication_may_have_occurred())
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

pub async fn check_execpolicy_for_warnings(
    config_stack: &ConfigLayerStack,
) -> Result<Option<ExecPolicyError>, ExecPolicyError> {
    match load_exec_policy(config_stack).await {
        Ok(_) => Ok(None),
        Err(error @ ExecPolicyError::ParsePolicy { .. }) => Ok(Some(error)),
        Err(error) => Err(error),
    }
}

fn exec_policy_message_for_display(source: &codex_execpolicy::Error) -> String {
    let message = source.to_string();
    if let Some(line) = message
        .lines()
        .find(|line| line.trim_start().starts_with("error: "))
    {
        return line.to_owned();
    }
    if let Some(first_line) = message.lines().next()
        && let Some((_, detail)) = first_line.rsplit_once(": starlark error: ")
    {
        return detail.trim().to_string();
    }

    message
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn parse_starlark_line_from_message(message: &str) -> Option<(PathBuf, usize)> {
    let first_line = message.lines().next()?.trim();
    let (path_and_position, _) = first_line.rsplit_once(": starlark error:")?;

    let mut parts = path_and_position.rsplitn(3, ':');
    let _column = parts.next()?.parse::<usize>().ok()?;
    let line = parts.next()?.parse::<usize>().ok()?;
    let path = PathBuf::from(parts.next()?);

    if line == 0 {
        return None;
    }

    Some((path, line))
}

pub fn format_exec_policy_error_with_source(error: &ExecPolicyError) -> String {
    match error {
        ExecPolicyError::ParsePolicy { path, source } => {
            let rendered_source = source.to_string();
            let structured_location = source
                .location()
                .map(|location| (PathBuf::from(location.path), location.range.start.line));
            let parsed_location = parse_starlark_line_from_message(&rendered_source);
            let location = match (structured_location, parsed_location) {
                (Some((_, 1)), Some((parsed_path, parsed_line))) if parsed_line > 1 => {
                    Some((parsed_path, parsed_line))
                }
                (Some(structured), _) => Some(structured),
                (None, parsed) => parsed,
            };
            let message = exec_policy_message_for_display(source);
            match location {
                Some((path, line)) => {
                    format!(
                        "{}:{}: {} (problem is on or around line {})",
                        path.display(),
                        line,
                        message,
                        line
                    )
                }
                None => format!("{path}: {message}"),
            }
        }
        _ => error.to_string(),
    }
}

pub async fn load_exec_policy(config_stack: &ConfigLayerStack) -> Result<Policy, ExecPolicyError> {
    // Disabled project layers already represent the trust decision, so hooks
    // and exec-policy loading can reuse the normal trusted-layer view.
    // Iterate the layers in increasing order of precedence, adding the *.rules
    // from each layer, so that higher-precedence layers can override
    // rules defined in lower-precedence ones.
    let mut policy_paths = Vec::new();
    for config_folder in exec_policy_config_folders(config_stack) {
        let policy_dir = config_folder.join(RULES_DIR_NAME);
        policy_paths.extend(collect_policy_files(&policy_dir).await?);
    }
    tracing::trace!(
        policy_paths = ?policy_paths,
        "loaded exec policies"
    );

    let mut parser = PolicyParser::new();
    for policy_path in &policy_paths {
        let path = policy_path.clone();
        let contents = spawn_blocking(move || read_policy_file(&path))
            .await
            .map_err(std::io::Error::other)
            .and_then(|result| result)
            .map_err(|source| ExecPolicyError::ReadFile {
                path: policy_path.clone(),
                source,
            })?;
        let identifier = policy_path.to_string_lossy();
        parser
            .parse_owned(&identifier, contents)
            .map_err(|source| ExecPolicyError::ParsePolicy {
                path: identifier.into_owned(),
                source,
            })?;
    }

    let policy = parser.build();
    tracing::debug!("loaded rules from {} files", policy_paths.len());
    tracing::trace!(rules = ?policy, "exec policy rules loaded");

    let policy = match config_stack.requirements().exec_policy.as_deref() {
        Some(requirements_policy) => policy.merge_requirements(requirements_policy.as_ref()),
        None => policy,
    };
    if !policy.network_rules().is_empty() {
        return Err(ExecPolicyError::UnsupportedNetworkRules);
    }
    Ok(policy)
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
        windows_sandbox_level,
        sandbox_permissions,
        used_complex_parsing,
        command_origin,
        execution_context,
    } = context;
    let file_system_sandbox_policy = permission_profile.file_system_sandbox_policy();
    // When the Windows sandbox backend is disabled, managed filesystem
    // restrictions are only a policy shape; there is no platform sandbox to
    // enforce the boundary. Keep that legacy case conservative while still
    // relying on the real Windows sandbox when it is enabled.
    let windows_managed_fs_restrictions_without_sandbox_backend = windows_sandbox_level
        == WindowsSandboxLevel::Disabled
        && profile_has_managed_filesystem_restrictions(permission_profile);

    if !used_complex_parsing
        && (approval_policy == AskForApproval::UnlessTrusted
            || windows_managed_fs_restrictions_without_sandbox_backend)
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
    if policy_command_might_be_dangerous(command, command_origin)
        || windows_managed_fs_restrictions_without_sandbox_backend
    {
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
        AskForApproval::OnRequest => {
            match file_system_sandbox_policy.kind {
                FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => {
                    // The user has indicated we should "just run" commands
                    // in their unrestricted environment, so we do so since the
                    // command has not been flagged as dangerous.
                    Decision::Allow
                }
                FileSystemSandboxKind::Restricted => {
                    // In restricted sandboxes, do not prompt for non-escalated,
                    // non-dangerous commands; let the sandbox enforce
                    // restrictions without a user prompt.
                    if sandbox_permissions.requests_sandbox_override() {
                        Decision::Prompt
                    } else {
                        Decision::Allow
                    }
                }
            }
        }
        AskForApproval::Granular(_) => match file_system_sandbox_policy.kind {
            FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => {
                // Mirror on-request behavior for unmatched commands; prompt-vs-reject is handled
                // by `prompt_is_rejected_by_policy`.
                Decision::Allow
            }
            FileSystemSandboxKind::Restricted => {
                if sandbox_permissions.requests_sandbox_override() {
                    Decision::Prompt
                } else {
                    Decision::Allow
                }
            }
        },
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
    if let Some(commands) = parse_shell_lc_plain_commands(command)
        && !commands.is_empty()
    {
        return ExecPolicyCommands {
            commands,
            used_complex_parsing: false,
            command_origin: ExecPolicyCommandOrigin::Generic,
        };
    }

    {
        if let Some(commands) =
            codex_shell_command::powershell::parse_noprofile_powershell_command_into_plain_commands(
                command,
            )
            && !commands.is_empty()
        {
            return ExecPolicyCommands {
                commands,
                used_complex_parsing: false,
                command_origin: ExecPolicyCommandOrigin::PowerShell,
            };
        }
    }

    if let Some(single_command) = parse_shell_lc_single_command_prefix(command) {
        return ExecPolicyCommands {
            commands: vec![single_command],
            used_complex_parsing: true,
            command_origin: ExecPolicyCommandOrigin::Generic,
        };
    }

    ExecPolicyCommands {
        commands: vec![command.to_vec()],
        used_complex_parsing: false,
        command_origin: ExecPolicyCommandOrigin::Generic,
    }
}

/// Derive a proposed execpolicy amendment when a command requires user approval
/// - If any execpolicy rule prompts, return None, because an amendment would not skip that policy requirement.
/// - Otherwise return the first heuristics Prompt.
/// - Examples:
/// - execpolicy: empty. Command: `["python"]`. Heuristics prompt -> `Some(vec!["python"])`.
/// - execpolicy: empty. Command: `["bash", "-c", "cd /some/folder && prog1 --option1 arg1 && prog2 --option2 arg2"]`.
///   Parsed commands include `cd /some/folder`, `prog1 --option1 arg1`, and `prog2 --option2 arg2`. If heuristics allow `cd` but prompt
///   on `prog1`, we return `Some(vec!["prog1", "--option1", "arg1"])`.
/// - execpolicy: contains a `prompt for prefix ["prog2"]` rule. For the same command as above,
///   we return `None` because an execpolicy prompt still applies even if we amend execpolicy to allow ["prog1", "--option1", "arg1"].
fn try_derive_execpolicy_amendment_for_prompt_rules(
    matched_rules: &[RuleMatch],
) -> Option<ExecPolicyAmendment> {
    if matched_rules
        .iter()
        .any(|rule_match| is_policy_match(rule_match) && rule_match.decision() == Decision::Prompt)
    {
        return None;
    }

    matched_rules
        .iter()
        .find_map(|rule_match| match rule_match {
            RuleMatch::HeuristicsRuleMatch {
                command,
                decision: Decision::Prompt,
            } => Some(ExecPolicyAmendment::from(command.clone())),
            _ => None,
        })
}

/// - Note: we only use this amendment when the command fails to run in sandbox and codex prompts the user to run outside the sandbox
/// - The purpose of this amendment is to bypass sandbox for similar commands in the future
/// - If any execpolicy rule matches, return None, because we would already be running command outside the sandbox
fn try_derive_execpolicy_amendment_for_allow_rules(
    matched_rules: &[RuleMatch],
) -> Option<ExecPolicyAmendment> {
    if matched_rules.iter().any(is_policy_match) {
        return None;
    }

    matched_rules
        .iter()
        .find_map(|rule_match| match rule_match {
            RuleMatch::HeuristicsRuleMatch {
                command,
                decision: Decision::Allow,
            } => Some(ExecPolicyAmendment::from(command.clone())),
            _ => None,
        })
}

fn approval_prefix_is_broad(prefix: &[String]) -> bool {
    let Some(program) = prefix.first() else {
        return true;
    };
    // A runtime remains broad when addressed by an absolute path or its Windows
    // executable spelling. Preserve argument matching for specific scripts.
    let program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    // A cmd prefix containing only switches still permits an arbitrary command
    // body. Recognize combinations and casing without banning a fixed body.
    if program == "cmd"
        && prefix[1..].iter().all(|arg| {
            matches!(
                arg.to_ascii_lowercase().as_str(),
                "/c" | "/k"
                    | "/d"
                    | "/q"
                    | "/s"
                    | "/a"
                    | "/u"
                    | "/e:on"
                    | "/e:off"
                    | "/f:on"
                    | "/f:off"
                    | "/v:on"
                    | "/v:off"
            )
        })
    {
        return true;
    }
    let args = &prefix[1..];
    let python = matches!(program, "python" | "python3" | "pythonw" | "py" | "pyw" | "pypy" | "pypy3")
        || program.strip_prefix("python3.").is_some_and(|minor| !minor.is_empty() && minor.bytes().all(|byte| byte.is_ascii_digit()));
    let shell = matches!(program, "bash" | "sh" | "zsh");
    let powershell = matches!(program, "powershell" | "pwsh");
    let script_runtime = python || shell || powershell
        || matches!(program, "node" | "perl" | "ruby" | "php" | "lua" | "julia" | "rscript" | "bun");
    if script_runtime && args.iter().all(|arg| arg.starts_with('-')) {
        return true;
    }
    // An interpreter prefix is not fixed when its last option introduces
    // the script/command and the operand has not yet been bound.
    if let Some(last) = args.last() {
        let lower = last.to_ascii_lowercase();
        if (python && matches!(last.as_str(), "-c" | "-m" | "-"))
            || (shell && last.starts_with('-') && !last.starts_with("--") && last.contains('c'))
            || (powershell && matches!(lower.as_str(), "-command" | "-c" | "-commandwithargs"
                | "-encodedcommand" | "-e" | "-ec" | "-enc" | "-file" | "-f"))
            || (script_runtime && matches!(last.as_str(), "-e" | "--eval" | "-r" | "--require"))
        {
            return true;
        }
    }
    BANNED_PREFIX_SUGGESTIONS.iter().any(|banned| {
        prefix.len() == banned.len()
            && program.eq_ignore_ascii_case(banned[0])
            && prefix[1..]
                .iter()
                .map(String::as_str)
                .zip(banned[1..].iter().copied())
                .all(|(actual, banned)| {
                    if matches!(program, "pwsh" | "powershell") {
                        actual.eq_ignore_ascii_case(banned)
                    } else {
                        actual == banned
                    }
                })
    })
}

fn derive_requested_execpolicy_amendment_from_prefix_rule(
    prefix_rule: Option<&Vec<String>>,
    matched_rules: &[RuleMatch],
    exec_policy: &Policy,
    commands: &[Vec<String>],
    exec_policy_fallback: &impl Fn(&[String]) -> Decision,
    match_options: &MatchOptions,
) -> Option<ExecPolicyAmendment> {
    let prefix_rule = prefix_rule?;
    if approval_prefix_is_broad(prefix_rule) {
        return None;
    }

    // if any policy rule already matches, don't suggest an additional rule that might conflict or not apply
    if matched_rules.iter().any(is_policy_match) {
        return None;
    }

    let amendment = ExecPolicyAmendment::new(prefix_rule.clone());
    if prefix_rule_would_approve_all_commands(
        exec_policy,
        &amendment.command,
        commands,
        exec_policy_fallback,
        match_options,
    ) {
        Some(amendment)
    } else {
        None
    }
}

fn prefix_rule_would_approve_all_commands(
    exec_policy: &Policy,
    prefix_rule: &[String],
    commands: &[Vec<String>],
    exec_policy_fallback: &impl Fn(&[String]) -> Decision,
    match_options: &MatchOptions,
) -> bool {
    let mut policy_with_prefix_rule = exec_policy.clone();
    if policy_with_prefix_rule
        .add_prefix_rule(prefix_rule, Decision::Allow)
        .is_err()
    {
        return false;
    }

    commands.iter().all(|command| {
        policy_with_prefix_rule
            .check_with_options(command, exec_policy_fallback, match_options)
            .decision
            == Decision::Allow
    })
}

/// Only return a reason when a policy rule drove the prompt decision.
fn derive_prompt_reason(command_args: &[String], evaluation: &Evaluation) -> Option<String> {
    let command = render_shlex_command(command_args);

    let most_specific_prompt = evaluation
        .matched_rules
        .iter()
        .filter_map(|rule_match| match rule_match {
            RuleMatch::PrefixRuleMatch {
                matched_prefix,
                decision: Decision::Prompt,
                justification,
                ..
            } => Some((matched_prefix.len(), justification.as_deref())),
            _ => None,
        })
        .max_by_key(|(matched_prefix_len, _)| *matched_prefix_len);

    match most_specific_prompt {
        Some((_matched_prefix_len, Some(justification))) => {
            Some(format!("`{command}` requires approval: {justification}"))
        }
        Some((_matched_prefix_len, None)) => {
            Some(format!("`{command}` requires approval by policy"))
        }
        None => None,
    }
}

fn render_shlex_command(args: &[String]) -> String {
    shlex_try_join(args.iter().map(String::as_str))
        .unwrap_or_else(|_| format!("argv {args:?} (cannot be represented as a shell command)"))
}

/// Derive a string explaining why the command was forbidden. If `justification`
/// is set by the user, this can contain instructions with recommended
/// alternatives, for example.
fn derive_forbidden_reason(command_args: &[String], evaluation: &Evaluation) -> String {
    let command = render_shlex_command(command_args);

    let most_specific_forbidden = evaluation
        .matched_rules
        .iter()
        .filter_map(|rule_match| match rule_match {
            RuleMatch::PrefixRuleMatch {
                matched_prefix,
                decision: Decision::Forbidden,
                justification,
                ..
            } => Some((matched_prefix, justification.as_deref())),
            _ => None,
        })
        .max_by_key(|(matched_prefix, _)| matched_prefix.len());

    match most_specific_forbidden {
        Some((_matched_prefix, Some(justification))) => {
            format!("`{command}` rejected: {justification}")
        }
        Some((matched_prefix, None)) => {
            let prefix = render_shlex_command(matched_prefix);
            format!("`{command}` rejected: policy forbids commands starting with `{prefix}`")
        }
        None => format!("`{command}` rejected: blocked by policy"),
    }
}

async fn collect_policy_files(dir: impl AsRef<Path>) -> Result<Vec<PathBuf>, ExecPolicyError> {
    let dir = dir.as_ref();
    let mut read_dir = match fs::read_dir(dir).await {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            });
        }
    };

    let mut policy_paths = Vec::new();
    while let Some(entry) =
        read_dir
            .next_entry()
            .await
            .map_err(|source| ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            })?
    {
        let path = entry.path();
        if !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext == RULE_EXTENSION)
        {
            continue;
        }
        let file_type = entry
            .file_type()
            .await
            .map_err(|source| ExecPolicyError::ReadDir {
                dir: dir.to_path_buf(),
                source,
            })?;
        // Amendments are written through a symlinked policy file, so its target
        // must be loaded too. A dangling link is equivalent to a missing file.
        let is_file = if file_type.is_symlink() {
            match fs::metadata(&path).await {
                Ok(metadata) => metadata.is_file(),
                Err(err) if err.kind() == ErrorKind::NotFound => false,
                Err(source) => return Err(ExecPolicyError::ReadFile { path, source }),
            }
        } else {
            file_type.is_file()
        };
        if is_file {
            policy_paths.push(path);
        }
    }

    policy_paths.sort();

    tracing::debug!(
        "loaded {} .rules files in {}",
        policy_paths.len(),
        dir.display()
    );
    Ok(policy_paths)
}

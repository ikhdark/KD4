//! Owns the typed preflight issue with its model text.

const SCRIPT_UNCHANGED: &str =
    " The script is unchanged. Inspect this search's exit status and stderr; ";
const KEEP_OTHER_RESULTS: &str =
    " Preserve successful results from other commands and correct only the failed search.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandPreflightIssueCode {
    CargoRegistryHome,
    DirectArgvPowerShellCmdlet,
    KnownFlagTypo,
    RgLiteralGlobPath,
    RgRustModulePath,
    SqliteOrderBy,
    PowerShellSyntax,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPreflightRetry {
    Argv { program: String, args: Vec<String> },
    PowerShellScript { script_body: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPreflightRejected {
    Argv(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CommandPreflightIssue {
    pub(super) code: CommandPreflightIssueCode,
    pub(super) rejected: CommandPreflightRejected,
    detail: String,
    pub(super) guidance: Option<String>,
    pub(super) retry: Option<CommandPreflightRetry>,
}

impl CommandPreflightIssue {
    pub(super) fn reject(
        code: CommandPreflightIssueCode,
        rejected: CommandPreflightRejected,
        detail: String,
        guidance: Option<String>,
        retry: Option<CommandPreflightRetry>,
    ) -> Self {
        Self {
            code,
            rejected,
            detail,
            guidance,
            retry,
        }
    }

    pub fn render_for_model(&self) -> String {
        let mut rendered = format!(
            "Command rejected: `{}`\nReason: {}",
            self.rejected.render_for_model(),
            self.detail
        );
        match &self.retry {
            Some(retry) => {
                rendered.push_str("\nUse: ");
                rendered.push_str(&retry.render_for_model());
                rendered.push('.');
            }
            None => {
                if let Some(guidance) = &self.guidance {
                    rendered.push_str("\nUse: ");
                    rendered.push_str(guidance);
                }
            }
        }
        rendered
    }

    pub(super) fn render_advisory_for_model(&self) -> String {
        let mut rendered = format!(
            "Command preflight advisory ({}): {}",
            self.code.tool_error_kind(),
            self.detail
        );
        if let Some(guidance) = &self.guidance {
            rendered.push_str(" To search it, ");
            rendered.push_str(guidance);
        }
        rendered.push_str(SCRIPT_UNCHANGED);
        rendered.push_str(crate::command_search::RG_PATH_ERROR_NOTE);
        rendered.push_str(KEEP_OTHER_RESULTS);
        rendered
    }
}

/// Names this issue in its advice; later search diagnostics look for it there.
pub const RG_LITERAL_GLOB_PATH: &str = "rg_literal_glob_path";

impl CommandPreflightIssueCode {
    pub(super) fn tool_error_kind(self) -> &'static str {
        match self {
            Self::CargoRegistryHome => "cargo_registry_home",
            Self::DirectArgvPowerShellCmdlet => "direct_argv_powershell_cmdlet",
            Self::KnownFlagTypo => "known_flag_typo",
            Self::RgLiteralGlobPath => RG_LITERAL_GLOB_PATH,
            Self::RgRustModulePath => "rg_rust_module_path",
            Self::SqliteOrderBy => "sqlite_order_by",
            Self::PowerShellSyntax => "powershell_syntax",
        }
    }
}

impl CommandPreflightRejected {
    pub(super) fn render_for_model(&self) -> String {
        match self {
            Self::Argv(argv) => truncate(&codex_shell_command::parse_command::shlex_join(argv)),
        }
    }
}

impl CommandPreflightRetry {
    pub(super) fn render_for_model(&self) -> String {
        match self {
            Self::Argv { program, args } => format!(
                "program: {}, args: [{}]",
                json_string(program),
                args.iter()
                    .map(|arg| json_string(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::PowerShellScript { script_body } => {
                format!("script_body: {}", json_string(script_body))
            }
        }
    }
}

/// A preflight refusal. Display is the unchanged model-facing text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPreflightError {
    /// The typed rejection; `None` when analysis itself failed.
    pub issue: Option<CommandPreflightIssueCode>,
    pub(super) message: String,
}

impl std::fmt::Display for CommandPreflightError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl CommandPreflightError {
    /// Only for handlers that return this before launching anything, so no
    /// command started either way. A typed rejection is the handler's own
    /// refusal. An analysis failure establishes no cause, so it stays `failed`
    /// and makes no retry claim.
    pub fn into_pre_launch_error(self, message: String) -> codex_tools::FunctionCallError {
        use codex_protocol::tool_failure::ToolFailure;
        use codex_protocol::tool_failure::ToolFailureCode;
        let failure = match self.issue {
            None => ToolFailure::no_effects(ToolFailureCode::Failed, message),
            Some(issue) => {
                let code = match issue {
                    CommandPreflightIssueCode::PowerShellSyntax => ToolFailureCode::InvalidSyntax,
                    _ => ToolFailureCode::InvalidInput,
                };
                ToolFailure::handler_refusal(code, message, issue.tool_error_kind())
            }
        };
        codex_tools::FunctionCallError::structured(failure)
    }
}

pub(super) fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("{value:?}"))
}

pub(super) fn truncate(value: &str) -> String {
    const MAX: usize = 240;
    if value.len() <= MAX {
        value.to_string()
    } else {
        let mut end = MAX;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &value[..end])
    }
}

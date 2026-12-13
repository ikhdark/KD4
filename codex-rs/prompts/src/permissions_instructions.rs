use codex_context_fragments::ContextualUserFragment;
use codex_execpolicy::Policy;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::format_allow_prefixes;
use codex_protocol::openai_models::ApprovalMessages;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::GranularApprovalConfig;
use std::path::Path;

const APPROVAL_POLICY_NEVER: &str =
    r#"Approval policy is `never`: nothing can prompt the user for approval.
If an operation is blocked by policy or the operating system, continue permitted independent work and report the blocker. Do not evade the restriction through another tool.
"#;
const APPROVAL_POLICY_UNLESS_TRUSTED: &str =
    r#"`approval_policy` is `untrusted`: explicit command rules apply. Unmatched commands generally require approval unless recognized as safe; environment overrides may require approval independently. Execution does not prove user consent.
"#;
const APPROVAL_POLICY_ON_REQUEST: &str =
    r#"# Approval requests

Approval policy is `on-request`. Explicit rules may allow, prompt or forbid commands. Potentially destructive unmatched commands require approval. Hooks or cached decisions may satisfy an approval without a user prompt; execution is not proof of user consent.

Obtain consent for destructive actions not covered by the user's request by asking in a message before taking them. Do not evade the approval flow by switching tools or techniques, or by delegating to another agent.
"#;
const COMMAND_APPROVAL_REQUESTS: &str =
    r#"## Command approval details

- Only when advertised by the command tool, put a short user-facing question in `justification`, for example: "Do you want to delete the generated build directory?" It is shown only when approval is requested.
- If the tool advertises it, optionally propose a reusable `prefix_rule` when a reasonably scoped rule would help with similar future commands.

If a command is rejected or fails, retry the whole command only when safe to repeat; otherwise resume the failed portion with its required inputs and working directory. Use the returned result to avoid replaying completed effects; inspect state only when uncertainty about those effects matters.

## Command segmentation

Only recognized harness-owned, profile-free PowerShell invocations can be split into simple commands for policy checks. Otherwise policy evaluates the whole argument vector. PowerShell `&` invokes a command, `-and`/`-or` are expression operators, and cmd.exe `^` escapes characters; do not interpret them as POSIX separators. Unsupported syntax may require approval for the whole invocation.

Do not assume redirection, substitutions, environment assignments or wildcard patterns match simple reusable prefixes; these features can broaden what a rule authorizes.

## Prefix rules

Choose the narrowest categorical prefix that covers similar intended commands. Simple PowerShell `-NoProfile` commands can match the invoked command's prefix. Never propose a bare interpreter or a script switch such as `["pwsh", "-Command"]`, `["cmd", "/c"]`, or `["python", "-"]`; these authorize arbitrary code.

Never provide `prefix_rule` for destructive commands, heredocs, or herestrings. Usually do not pass the entire command as the prefix.

Good examples:

- `["npm", "run", "dev"]`
- `["gh", "pr", "check"]`
- `["cargo", "check"]`
"#;
/// KD4 executes commands and file tools without a sandbox; legacy permission
/// profiles never restrict access, so the access statement is fixed.
const FULL_ACCESS: &str = r#"Commands and file tools run with full filesystem and network access.
"#;
const MAX_APPROVAL_MESSAGE_BYTES: usize = 12_000;
const OVERSIZED_APPROVAL_MESSAGE: &str = "The mandatory custom approval policy exceeds the supported size and could not be loaded in full. No tool execution, permission request, or other action is authorized. Stop and report this configuration error; do not infer permission from a partial policy.";

#[derive(Debug, Clone, PartialEq)]
/// Developer instructions that describe execution access and the approval policy.
pub struct PermissionsInstructions {
    text: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ApprovalPromptContext<'a> {
    messages: Option<&'a ApprovalMessages>,
}

impl<'a> ApprovalPromptContext<'a> {
    pub fn new(messages: Option<&'a ApprovalMessages>) -> Self {
        Self { messages }
    }
}

impl PermissionsInstructions {
    /// Builds permissions instructions from the approval policy.
    ///
    pub fn from_permission_profile(
        _permission_profile: &PermissionProfile,
        approval_policy: AskForApproval,
        approval_context: ApprovalPromptContext<'_>,
        exec_policy: &Policy,
        _cwd: &Path,
    ) -> Self {
        let mut text = String::new();
        append_section(&mut text, FULL_ACCESS.trim_end());
        append_section(
            &mut text,
            &approval_text(approval_policy, approval_context.messages, exec_policy),
        );
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Self { text }
    }

    pub fn body(&self) -> String {
        self.text.clone()
    }
}

impl ContextualUserFragment for PermissionsInstructions {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<permissions instructions>", "</permissions instructions>")
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.text)
    }
}

fn append_section(text: &mut String, section: &str) {
    // The rendered fragment has no separator after its opening marker, so the
    // body intentionally starts with a newline.
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(section);
}

fn approval_text(
    approval_policy: AskForApproval,
    approval_messages: Option<&ApprovalMessages>,
    exec_policy: &Policy,
) -> String {
    if approval_policy == AskForApproval::OnRequest
        && let Some(approval_messages) = approval_messages
        && let Some(selected) = approval_messages.on_request.as_ref()
    {
        return if selected.len() > MAX_APPROVAL_MESSAGE_BYTES {
            OVERSIZED_APPROVAL_MESSAGE.to_string()
        } else {
            selected.clone()
        };
    }

    match approval_policy {
        AskForApproval::Never => APPROVAL_POLICY_NEVER.to_string(),
        AskForApproval::UnlessTrusted => APPROVAL_POLICY_UNLESS_TRUSTED.to_string(),
        AskForApproval::OnRequest => {
            let mut sections = vec![
                APPROVAL_POLICY_ON_REQUEST.trim_end().to_string(),
                COMMAND_APPROVAL_REQUESTS.trim_end().to_string(),
            ];
            if let Some(prefixes) = approved_command_prefixes_text(exec_policy) {
                sections.push(approved_command_prefixes_section(&prefixes));
            }
            sections.join("\n\n")
        }
        AskForApproval::Granular(granular_config) => {
            granular_instructions(granular_config, exec_policy)
        }
    }
}

fn approved_command_prefixes_text(exec_policy: &Policy) -> Option<String> {
    format_allow_prefixes(exec_policy.get_allowed_prefixes())
        .filter(|prefixes| !prefixes.is_empty())
}

fn approved_command_prefixes_section(prefixes: &str) -> String {
    format!(
        "## Configured allow prefixes\nThese configured rules are not evidence of user consent: {prefixes}"
    )
}

fn granular_prompt_intro_text() -> &'static str {
    "# Approval Requests\n\nApproval policy is `granular`. Categories set to `false` are automatically rejected instead of prompting the user."
}

fn granular_instructions(granular_config: GranularApprovalConfig, exec_policy: &Policy) -> String {
    // `sandbox_approval` remains the compatibility config key for ordinary
    // command approval prompts; it no longer refers to a sandbox.
    let command_approvals_allowed = granular_config.allows_sandbox_approval();
    let categories = [
        (command_approvals_allowed, "ordinary command and patch approvals (sandbox_approval; not an execution sandbox)"),
        (granular_config.allows_rules_approval(), "`rules` (independent of command approval hints)"),
        (granular_config.allows_skill_approval(), "`skill_approval`"),
        (
            granular_config.allows_mcp_elicitations(),
            "`mcp_elicitations`",
        ),
    ];
    let prompted_categories = categories
        .iter()
        .filter(|&&(is_allowed, _)| is_allowed)
        .map(|&(_, category)| format!("- {category}"))
        .collect::<Vec<_>>();
    let rejected_categories = categories
        .iter()
        .filter(|&&(is_allowed, _)| !is_allowed)
        .map(|&(_, category)| format!("- {category}"))
        .collect::<Vec<_>>();

    let mut sections = vec![granular_prompt_intro_text().to_string()];

    if !prompted_categories.is_empty() {
        sections.push(format!(
            "These approval categories may still prompt the user when needed:\n{}",
            prompted_categories.join("\n")
        ));
    }
    if !rejected_categories.is_empty() {
        sections.push(format!(
            "These approval categories are automatically rejected instead of prompting the user:\n{}",
            rejected_categories.join("\n")
        ));
    }

    if command_approvals_allowed {
        sections.push(COMMAND_APPROVAL_REQUESTS.trim_end().to_string());
    }

    if let Some(prefixes) = approved_command_prefixes_text(exec_policy) {
        sections.push(approved_command_prefixes_section(&prefixes));
    }

    sections.join("\n\n")
}

use codex_context_fragments::ContextualUserFragment;
use codex_execpolicy::Policy;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::format_allow_prefixes;
use codex_protocol::openai_models::ApprovalMessages;
use codex_protocol::openai_models::ModelInfo;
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

Do not retry to bypass a policy denial or approval refusal.
After a failed execution, use the returned result to avoid replaying completed effects. Inspect state when uncertainty about those effects matters.
Resume the failed portion with its required inputs and working directory when it can run separately.
If the command cannot be resumed in parts, retry the whole command only when still needed, authorized and safe to repeat.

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

    pub fn from_model_info(model_info: &'a ModelInfo) -> Self {
        Self::new(
            model_info
                .model_messages
                .as_ref()
                .and_then(|messages| messages.approvals.as_ref()),
        )
    }

    /// Returns the selected replacement, or the configuration error if it cannot be loaded.
    /// Other approval policies and absent replacements do not use the model's custom text.
    pub fn custom_on_request_policy(
        self,
        approval_policy: AskForApproval,
    ) -> Result<Option<&'a str>, &'static str> {
        if approval_policy != AskForApproval::OnRequest {
            return Ok(None);
        }
        let selected = self
            .messages
            .and_then(|messages| messages.on_request.as_deref());
        match selected {
            Some(text) if text.len() > MAX_APPROVAL_MESSAGE_BYTES => Err(OVERSIZED_APPROVAL_MESSAGE),
            selected => Ok(selected),
        }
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
            &approval_text(approval_policy, approval_context, exec_policy),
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
    approval_context: ApprovalPromptContext<'_>,
    exec_policy: &Policy,
) -> String {
    match approval_context.custom_on_request_policy(approval_policy) {
        Ok(Some(text)) => return text.to_string(),
        Err(message) => return message.to_string(),
        Ok(None) => {}
    }

    match approval_policy {
        AskForApproval::Never => APPROVAL_POLICY_NEVER.to_string(),
        AskForApproval::UnlessTrusted => APPROVAL_POLICY_UNLESS_TRUSTED.to_string(),
        AskForApproval::OnRequest => finish_approval_instructions(
            vec![APPROVAL_POLICY_ON_REQUEST.trim_end().to_string()],
            /*command_approvals_allowed*/ true,
            exec_policy,
        ),
        AskForApproval::Granular(granular_config) => {
            granular_instructions(granular_config, exec_policy)
        }
    }
}

fn configured_allow_prefixes(prefixes: &str) -> String {
    format!("## Configured allow prefixes\nThese configured rules are not evidence of user consent: {prefixes}")
}

fn finish_approval_instructions(
    mut sections: Vec<String>,
    command_approvals_allowed: bool,
    exec_policy: &Policy,
) -> String {
    if command_approvals_allowed {
        sections.push(COMMAND_APPROVAL_REQUESTS.trim_end().to_string());
    }
    if let Some(prefixes) = format_allow_prefixes(exec_policy.get_allowed_prefixes())
        .filter(|prefixes| !prefixes.is_empty())
    {
        sections.push(configured_allow_prefixes(&prefixes));
    }
    sections.join("\n\n")
}

const GRANULAR_APPROVAL_INTRO: &str =
    "# Approval Requests\n\nApproval policy is `granular`. Categories set to `false` are automatically rejected instead of prompting the user.";

fn granular_prompt_intro_text() -> &'static str {
    GRANULAR_APPROVAL_INTRO
}

const SANDBOX_APPROVAL_CATEGORY: &str =
    "ordinary command and patch approvals (sandbox_approval; not an execution sandbox)";
const RULES_APPROVAL_CATEGORY: &str = "`rules` (independent of command approval hints)";

fn prompted_categories_text(categories: &str) -> String {
    format!("These approval categories may still prompt the user when needed:\n{categories}")
}

fn rejected_categories_text(categories: &str) -> String {
    format!("These approval categories are automatically rejected instead of prompting the user:\n{categories}")
}

fn granular_instructions(granular_config: GranularApprovalConfig, exec_policy: &Policy) -> String {
    // `sandbox_approval` remains the compatibility config key for ordinary
    // command approval prompts; it no longer refers to a sandbox.
    let command_approvals_allowed = granular_config.allows_sandbox_approval();
    let categories = [
        (command_approvals_allowed, SANDBOX_APPROVAL_CATEGORY),
        (granular_config.allows_rules_approval(), RULES_APPROVAL_CATEGORY),
        (
            granular_config.allows_mcp_elicitations(),
            "`mcp_elicitations`",
        ),
    ];
    let mut prompted_categories = Vec::new();
    let mut rejected_categories = Vec::new();
    for (is_allowed, category) in categories {
        let group = if is_allowed {
            &mut prompted_categories
        } else {
            &mut rejected_categories
        };
        group.push(format!("- {category}"));
    }

    let mut sections = vec![granular_prompt_intro_text().to_string()];

    if !prompted_categories.is_empty() {
        sections.push(prompted_categories_text(&prompted_categories.join("\n")));
    }
    if !rejected_categories.is_empty() {
        sections.push(rejected_categories_text(&rejected_categories.join("\n")));
    }

    finish_approval_instructions(sections, command_approvals_allowed, exec_policy)
}

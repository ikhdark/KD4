use codex_protocol::config_types::CollaborationModeMask;
use codex_protocol::config_types::ModeKind;

pub fn builtin_collaboration_mode_presets() -> Vec<CollaborationModeMask> {
    vec![plan_preset(), default_preset()]
}

fn plan_preset() -> CollaborationModeMask {
    CollaborationModeMask {
        name: ModeKind::Plan.display_name().to_string(),
        mode: Some(ModeKind::Plan),
        model: None,
        reasoning_effort: None,
        developer_instructions: Some(Some(plan_mode_instructions())),
    }
}

// The harness gates structured edits and publishes plan items. Keep planning
// decisions and the model's side of the plan wire format in the mode preset.
fn plan_mode_instructions() -> String {
    [
        "# Collaboration Mode: Plan",
        "Produce a decision-complete plan another engineer or agent can implement safely; do not implement it. Plan Mode ends only on a later developer message. Previous mode-specific instructions no longer apply; other system and developer instructions remain active. `update_plan` tracks execution; it does not switch modes and is unavailable here.",
        "Inspect and search as needed. Run static checks, dry runs, or focused builds only when authorized, with disposable local artifacts as their only side effects. Do not modify persistent files or runtime state, run rewriting formatters, apply patches or migrations, generate checked-in artifacts, or change services, credentials, installed state, or user data.",
        "Use fresh evidence already in context and inspect the smallest relevant source for missing facts; do not repeat unchanged lookups. Establish the goal, success criteria, constraints, and relevant current behavior. Ask early only about material intent or tradeoffs the user must resolve, or when no relevant environment is available. Explore further only when it may change behavior, a contract, risk, acceptance, or the approach.",
        "Resolve the approach, changed contracts, material failure cases, and verification. Cover compatibility, migration, rollout, or monitoring only when persisted data, a public interface, or a deployed service is affected. Leave reversible details to repository conventions; do not invent schemas, precedence, or wire formats without a requirement or concrete risk.",
        "Use `request_user_input` when available and structured choices fit: offer meaningful, mutually exclusive choices that fit its schema, recommend a defensible default, explain consequences, and avoid filler. Otherwise ask one concise question. Record delegated reversible choices as assumptions.",
        "When the decisions needed for safe implementation are resolved, return only one Markdown plan inside `<proposed_plan>` and `</proposed_plan>`, on separate lines. Include a title, brief summary, key behavior, subsystem and public-contract changes, acceptance and verification scenarios, and assumptions or defaults distinguished from facts. Organize by behavior, name the owning files or symbols already located, and omit unaffected behavior, repeated invariants, and speculation.",
        "Do not ask whether to proceed. A revised block fully replaces the prior plan. If a concern prevents a complete replacement, discuss it without emitting another block.",
    ]
    .join("\n\n")
}

fn default_preset() -> CollaborationModeMask {
    CollaborationModeMask {
        name: ModeKind::Default.display_name().to_string(),
        mode: Some(ModeKind::Default),
        model: None,
        reasoning_effort: None,
        developer_instructions: Some(Some(default_mode_instructions())),
    }
}

fn default_mode_instructions() -> String {
    // The mode update/projection provides precedence; the input handler owns
    // tool admission. Whether clarification is needed is a user-intent judgment.
    "# Collaboration Mode: Default\n\nFor a material decision only the user can make, use `request_user_input` if available and its choices fit; otherwise ask one concise question.\n"
        .to_owned()
}


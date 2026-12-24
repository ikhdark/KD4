use super::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use sha2::Digest;

const WORKFLOW_INTRO: &str = concat!(
    "Workflow checkpoint: Reapply these policies from the current base instructions, together ",
    "with applicable AGENTS.md guidance. These are references, not replacement rules, a deadline, ",
    "a scope reduction, a completion verdict, or a permission change. Leave finished workers idle ",
    "unless their remaining scope is still owed.",
);
const VERIFICATION_CLOSURE_INTRO: &str = concat!(
    "Verification-closure checkpoint: Reapply these current authoritative policies before handback. ",
    "A policy reference is not evidence that its requirement has been satisfied. Optional deployment ",
    "is not a blocker unless the request requires it; lack of a universal guarantee does not add acceptance criteria.",
);
const RETAINED_REMINDER: &str = concat!(
    "Workflow checkpoint: Reapply the current authoritative policy references above and applicable ",
    "AGENTS.md guidance. No deadline or change to scope, permissions, or completion status.",
);

const WORKFLOW_POLICIES: [PolicyReference; 4] = [
    PolicyReference("scope.requested-outcome"),
    PolicyReference("scope.in-scope-findings"),
    PolicyReference("changes.workflow-recovery"),
    PolicyReference("evidence.reuse"),
];
const AUTHORED_REVIEW_POLICY: PolicyReference = PolicyReference("review.coverage");
const FILE_EDIT_POLICY: PolicyReference = PolicyReference("changes.code-preservation");
const GUIDANCE_EDIT_POLICY: PolicyReference = PolicyReference("changes.guidance-preservation");
const VERIFICATION_POLICIES: [PolicyReference; 2] = [
    PolicyReference("validation.contract"),
    PolicyReference("validation.final-source"),
];
const EMBEDDED_COMPLETION_POLICY: PolicyReference = PolicyReference("completion.finish-and-report");
// Authored policies keep the established annotation IDs and checkpoint text.
const AUTHORED_COMPLETION_POLICIES: [PolicyReference; 4] = [
    PolicyReference("completion.requested-outcome"),
    PolicyReference("completion.stop-verified-fix"),
    PolicyReference("completion.reconcile"),
    PolicyReference("completion.blockers"),
];

pub struct WorkflowCheckpointActivity {
    pub file_edits_observed: bool,
    pub guidance_edits_observed: bool,
    pub effects_unverified: bool,
}

pub struct WorkflowCheckpoint {
    text: String,
}

impl WorkflowCheckpoint {
    pub fn has_authored_references(text: &str) -> bool {
        let definitions = PolicyDefinitions::from_text(text);
        WORKFLOW_POLICIES
            .into_iter()
            .chain([AUTHORED_REVIEW_POLICY, FILE_EDIT_POLICY, GUIDANCE_EDIT_POLICY])
            .chain(VERIFICATION_POLICIES)
            .chain(AUTHORED_COMPLETION_POLICIES)
            .any(|policy| definitions.get(policy.0).is_some())
    }

    pub fn for_history(
        items: &[ResponseItem],
        base_policy: &str,
        activity: WorkflowCheckpointActivity,
        uses_embedded_policy: bool,
    ) -> Self {
        // Check the retained bytes, not a delivery flag: resume, rollback and
        // compaction can remove the policy without resetting reminder counters.
        // Exact developer text also avoids treating quoted or partial policy as
        // a surviving copy. Never rewrite a previously sent history item.
        // Embedded policy IDs are host-only. Use the headings from the same
        // macro as the visible text, bound to the current policy revision.
        // Authored overrides retain their own annotation references.
        let definitions = PolicyDefinitions::from_text(base_policy);
        let mut text = String::from(WORKFLOW_INTRO);
        if uses_embedded_policy {
            let revision = hex::encode(sha2::Sha256::digest(base_policy.as_bytes()));
            text.push_str(&format!(" Policy revision: {}.", &revision[..12]));
        }
        text.push('\n');
        for policy in WORKFLOW_POLICIES {
            policy.append_to(&mut text, &definitions, uses_embedded_policy);
        }
        if !uses_embedded_policy {
            AUTHORED_REVIEW_POLICY.append_to(&mut text, &definitions, uses_embedded_policy);
        }
        if activity.file_edits_observed {
            text.push_str("Task activity: file edits observed.\n");
        }
        if activity.effects_unverified {
            text.push_str("Tracking may not cover all workspace effects. This does not invalidate confirmed edits or establish additional changes.\n");
        }
        if activity.file_edits_observed || activity.effects_unverified {
            FILE_EDIT_POLICY.append_to(&mut text, &definitions, uses_embedded_policy);
        }
        if activity.guidance_edits_observed {
            text.push_str("Task activity: documentation/guidance edits observed.\n");
        }
        // Keep preservation reminders for untracked effects without
        // asserting that documentation or guidance was changed.
        if activity.guidance_edits_observed || activity.effects_unverified {
            GUIDANCE_EDIT_POLICY.append_to(&mut text, &definitions, uses_embedded_policy);
        }
        text.push_str(VERIFICATION_CLOSURE_INTRO);
        text.push('\n');
        for policy in VERIFICATION_POLICIES {
            policy.append_to(&mut text, &definitions, uses_embedded_policy);
        }
        if uses_embedded_policy {
            EMBEDDED_COMPLETION_POLICY.append_to(&mut text, &definitions, uses_embedded_policy);
        } else {
            for policy in AUTHORED_COMPLETION_POLICIES {
                policy.append_to(&mut text, &definitions, uses_embedded_policy);
            }
        }
        let checkpoint = Self {
            text: text.trim().to_string(),
        };
        let full = checkpoint.render();
        let reminder = Self { text: RETAINED_REMINDER.to_string() };
        let compact = reminder.render();
        // A reminder refers to the most recent full checkpoint. An older
        // match behind a different policy/activity snapshot is not enough.
        let retained = items.iter().rev().filter_map(Self::checkpoint_text)
            .find(|text| *text != compact);
        if retained == Some(full.as_str()) {
            reminder
        } else {
            checkpoint
        }
    }

    fn checkpoint_text(item: &ResponseItem) -> Option<&str> {
        let ResponseItem::Message { role, content, .. } = item else { return None };
        if role != "developer" {
            return None;
        }
        let (start, end) = Self::type_markers();
        content.iter().rev().find_map(|part| match part {
            ContentItem::InputText { text } if text.starts_with(start) && text.ends_with(end) => {
                Some(text.as_str())
            }
            _ => None,
        })
    }

    pub fn is_owner_instruction(author: &str, recipient: &str) -> bool {
        recipient.strip_prefix(author).is_some_and(|tail| tail.starts_with('/'))
    }

    pub fn is_instruction_boundary(item: &ResponseItem) -> bool {
        match item {
            ResponseItem::AgentMessage { author, recipient, .. } => Self::is_owner_instruction(author, recipient),
            _ => codex_context_fragments::is_user_turn_boundary(item),
        }
    }

    /// Keep the first reminder per user turn and after a changed checkpoint.
    /// Inspect retained history so compaction or rollback can re-arm delivery.
    pub fn is_repeated_reminder(&self, items: &[ResponseItem]) -> bool {
        self.text == RETAINED_REMINDER
            && items.iter().rev()
                .take_while(|item| !Self::is_instruction_boundary(item))
                .find_map(Self::checkpoint_text)
                .is_some_and(|text| text == self.render())
    }
}

#[derive(Clone, Copy)]
struct PolicyReference(&'static str);

impl PolicyReference {
    fn append_to(self, text: &mut String, definitions: &PolicyDefinitions<'_>, embedded: bool) {
        let Self(id) = self;
        // Authored overrides need not define the whole built-in policy set.
        // An incomplete or conflicting annotation still needs a diagnostic.
        if !embedded && !definitions.0.contains_key(id) {
            return;
        }
        if let Some(body) = definitions.get(id) {
            if embedded && let Some(heading) = body.lines().next()
                && let Some(title) = heading.strip_prefix("### ").or_else(|| heading.strip_prefix("## "))
            {
                text.push_str("- ");
                text.push_str(title);
                text.push('\n');
                return;
            }
            // A changed policy changes the full-fragment identity. Historical
            // notices remain append-only and never become a stale policy copy.
            let digest = hex::encode(sha2::Sha256::digest(body.as_bytes()));
            text.push_str(&format!("policy: {id} (sha256:{})\n", &digest[..12]));
        } else {
            tracing::warn!(
                policy_id = id,
                "workflow checkpoint policy reference is missing or ambiguous"
            );
            text.push_str(&format!("Unresolved policy reference: {id}; consult the current instructions, not an inferred replacement.\n"));
        }
    }
}

#[derive(Default)]
struct PolicyDefinition<'a> {
    starts: usize,
    ends: usize,
    body: Option<&'a str>,
    redundant: bool,
    conflicting: bool,
}

#[derive(Default)]
struct PolicyDefinitions<'a>(std::collections::BTreeMap<&'a str, PolicyDefinition<'a>>);

impl<'a> PolicyDefinitions<'a> {
    fn from_text(text: &'a str) -> Self {
        // Inline and fenced examples in an authored override are neither
        // definitions nor duplicates. Preflight and rendering use this grammar.
        let mut definitions = Self::default();
        let mut open = None;
        let mut fence = None;
        let mut offset = 0;
        for raw in text.split_inclusive('\n') {
            let line_start = offset;
            offset += raw.len();
            let line = raw.trim_end();
            let after_indent = line.trim_start_matches(' ');
            if line.len() - after_indent.len() <= 3
                && let Some(marker @ (b'`' | b'~')) = after_indent.bytes().next()
            {
                let width = after_indent.bytes().take_while(|&byte| byte == marker).count();
                if width >= 3 {
                    match fence {
                        None => fence = Some((marker, width)),
                        Some((opened, minimum))
                            if marker == opened
                                && width >= minimum
                                && after_indent[width..].is_empty() =>
                        {
                            fence = None;
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            if fence.is_some() {
                continue;
            }
            if let Some(id) = line
                .strip_prefix("<!-- policy:")
                .and_then(|line| line.strip_suffix(" -->"))
            {
                definitions.0.entry(id).or_default().starts += 1;
                open = Some((id, offset));
            } else if let Some(id) = line
                .strip_prefix("<!-- /policy:")
                .and_then(|line| line.strip_suffix(" -->"))
            {
                let entry = definitions.0.entry(id).or_default();
                entry.ends += 1;
                if let Some((opened, body_start)) = open.take()
                    && opened == id
                {
                    let body = text[body_start..line_start].trim();
                    if !body.is_empty() {
                        if let Some(first) = entry.body {
                            entry.redundant |= first == body;
                            entry.conflicting |= first != body;
                        } else {
                            entry.body = Some(body);
                        }
                    }
                }
            }
        }
        definitions
    }

    fn get(&self, id: &str) -> Option<&'a str> {
        match self.0.get(id) {
            Some(PolicyDefinition {
                starts: 1,
                ends: 1,
                body,
                ..
            }) => *body,
            _ => None,
        }
    }
}

impl WorkflowCheckpoint {
    /// Diagnose duplicate top-level definitions without changing policy or admission.
    pub fn audit_effective_policy(text: &str) {
        if !text.contains("<!-- policy:") {
            return;
        }
        for (id, definition) in PolicyDefinitions::from_text(text).0 {
            if id.is_empty()
                || id.len() > 80
                || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b".:_-".contains(&c))
            {
                continue;
            }
            if definition.redundant {
                tracing::info!(policy_id = id, "instruction preflight: redundant policy id");
            }
            if definition.conflicting {
                tracing::warn!(policy_id = id, "instruction preflight: conflicting policy id");
            }
        }
    }
}

impl ContextualUserFragment for WorkflowCheckpoint {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<workflow_checkpoint>", "</workflow_checkpoint>")
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.text)
    }
}

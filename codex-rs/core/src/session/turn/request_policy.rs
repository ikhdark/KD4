//! Owns the base instructions a request carries.

use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::models::BASE_POLICY_REFERENCES;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::default_base_instructions_shared;

use crate::session::turn::answer_delivery::NoProseAuthorization;
use crate::session::turn_context::TurnContext;

enum RequestPolicySource {
    Default(Arc<str>),
    Prepared(Arc<BaseInstructions>),
}

impl RequestPolicySource {
    pub(super) fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Default(left), Self::Default(right)) => Arc::ptr_eq(left, right),
            (Self::Prepared(left), Self::Prepared(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub(super) fn text(&self) -> &str {
        match self {
            Self::Default(text) => text,
            Self::Prepared(base) => &base.text,
        }
    }
}

struct ComposedRequestPolicy {
    source: RequestPolicySource,
    allow_no_prose: bool,
    instructions: Arc<BaseInstructions>,
}

#[derive(Default)]
struct RequestPolicyCache(Mutex<Option<ComposedRequestPolicy>>);

pub(in crate::session::turn) fn no_prose_authorized(turn: &TurnContext) -> bool {
    turn.final_output_json_schema.is_none()
        && turn.extension_data.get::<NoProseAuthorization>().is_some()
}

/// The instructions of normal sampling and compaction alike: the compiled default, or the
/// configured instructions in its place.
pub(crate) fn policy_base_instructions(turn: &TurnContext) -> Arc<BaseInstructions> {
    request_policy(turn).0
}

pub(in crate::session::turn) fn request_policy(turn: &TurnContext) -> (Arc<BaseInstructions>, Option<&'static str>) {
    let (source, embedded_policy_source) = if !turn.model_info.uses_default_base_instructions {
        (RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions)), None)
    } else {
        (
            RequestPolicySource::Default(default_base_instructions_shared()),
            Some(BASE_POLICY_REFERENCES),
        )
    };
    let allow_no_prose = no_prose_authorized(turn);
    let cache = turn.extension_data.get_or_init(RequestPolicyCache::default);
    let mut entry = cache.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = entry.as_ref()
        && entry.allow_no_prose == allow_no_prose
        && entry.source.matches(&source)
    {
        return (Arc::clone(&entry.instructions), embedded_policy_source);
    }

    // The single-entry cache only avoids combining unchanged text and overlays
    // again; it does not decide the current turn's authority.
    const POLICY_OVERLAY: &str = concat!(
        "\n\n<validation_policy>\n",
        "Only behavioral verification validates work: run the changed code on a real case after the last edit that can affect it and observe the actual result.\n",
        "A compile, build, type check, linter, format check or test run is feedback for your next edit. It never validates anything, whatever it reports: ",
        "do not call it verification, and do not use it to say that something works or is done. ",
        "When permitted, use compiler feedback such as cargo check or tsc --noEmit on the affected package if it can change your next edit, not after every edit. ",
        "Build a requested artifact or the smallest target that a run needs. Before retrying a failed build, confirm the target is still necessary.\n",
        "Live benchmarks are part of behavioral verification. ",
        "For an authorized implementation with a performance objective or a change whose behavior depends on a provider, run the necessary live benchmark in the same turn without a separate request.\n",
        "Exercise the affected operation directly on a real workload with the final code and inspect the consumer's result. ",
        "Use the actual provider when the result depends on it; offline replay cannot substitute. Local performance work alone needs no provider call.\n",
        "Keep runs isolated and bounded by existing permissions and limits. Reuse applicable runs across workers rather than launching duplicates.\n",
        "Which changed files have run is seen without any special tool or report. In every language a command counts that visibly runs them: the script or program itself, one that was built from them after the edit, or a server or page that something then uses. ",
        "KD4 holds a finished answer once for missing runs. It recognizes some comment and spacing edits automatically; they never count as runs. ",
        "If the user excluded runs, or nothing you may do reaches a file, say in the answer what stays unverified and why.\n",
        "Never create tests that would be saved in a project, whether by patch, script or command: the user wants no tests to maintain. ",
        "Changing or deleting existing tests where the requested change calls for it is allowed, and existing tests may run as feedback only when permitted.\n",
        "Explicit user restrictions, permissions and built-in safeguards still apply. ",
        "Consume already-running work through its owner without launching duplicates.\n",
        "</validation_policy>\n",
        "\n<task_authorization>\n",
        "A planning-only or read-only request authorizes analysis and reporting, not implementation or workspace edits. ",
        "Authorized implementation does not require a mode switch. ",
        "For a material decision only the user can make, use request_user_input if available and its choices fit; otherwise ask one concise question.\n",
        "</task_authorization>",
    );
    const ANSWER_DELIVERY: &str = concat!(
        "\n\n<answer_delivery>\n",
        "The original turn/start request explicitly permits completion without prose. ",
        "After completing all required work, you may declare that disposition with an exactly empty completed final_answer message, not an absent final item, commentary, or an interrupted response. ",
        "This permission does not waive completion hooks or a truthful blocker. ",
        "Later accepted input revokes this permission.\n",
        "</answer_delivery>",
    );
    let answer_delivery = if allow_no_prose { ANSWER_DELIVERY } else { "" };
    let mut text = String::with_capacity(
        source.text().len() + POLICY_OVERLAY.len() + answer_delivery.len(),
    );
    text.push_str(source.text());
    text.push_str(POLICY_OVERLAY);
    text.push_str(answer_delivery);
    let instructions = Arc::new(BaseInstructions { text });
    *entry = Some(ComposedRequestPolicy {
        source,
        allow_no_prose,
        instructions: Arc::clone(&instructions),
    });
    (instructions, embedded_policy_source)
}

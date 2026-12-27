//! Owns the base instructions a request carries.

use std::sync::Arc;
use std::sync::Mutex;

use codex_protocol::models::BaseInstructions;

use crate::session::turn::answer_delivery::NoProseAuthorization;
use crate::session::turn_context::TurnContext;

enum RequestPolicySource {
    Live(Arc<str>),
    Prepared(Arc<BaseInstructions>),
}

impl RequestPolicySource {
    pub(super) fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Live(left), Self::Live(right)) => Arc::ptr_eq(left, right),
            (Self::Prepared(left), Self::Prepared(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub(super) fn text(&self) -> &str {
        match self {
            Self::Live(text) => text,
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

/// Refresh the default policy for normal sampling and compaction alike. Explicit
/// overrides and authored catalog policies retain their replacement semantics.
pub(crate) async fn validation_mode_base_instructions(turn: &TurnContext) -> Arc<BaseInstructions> {
    request_policy(turn).await.0
}

pub(in crate::session::turn) async fn request_policy(turn: &TurnContext) -> (Arc<BaseInstructions>, Option<&'static str>) {
    let (source, embedded_policy_source) = if !turn.model_info.uses_default_base_instructions {
        (RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions)), None)
    } else if let Some((text, policy)) =
        codex_protocol::models::embedded_base_policy_if_not_overridden()
    {
        (RequestPolicySource::Live(text), policy)
    } else {
        match tokio::task::spawn_blocking(codex_protocol::models::default_base_policy_shared).await {
            Ok((text, policy)) => (RequestPolicySource::Live(text), policy),
            Err(error) => {
                tracing::warn!(target: "codex_core::session::turn", %error, "retaining prepared default instructions after reload worker failure");
                (RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions)), None)
            }
        }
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

    // Each request uses the policy it just observed. The single-entry cache
    // only avoids combining unchanged text and overlays again; it does not
    // participate in observing the file or deciding current turn authority.
    const POLICY_OVERLAY: &str = concat!(
        "\n\n<validation_mode>\n",
        "Full .5 is the only validation policy. ",
        "Do not run validation checks, including compilation checks, syntax checks, lint, formatting verification, and schema checks. ",
        "The ban applies whether launched directly or through a wrapper. ",
        "Tests and test suites must not be run, and authoring test code is forbidden in every language. ",
        "Byte-for-byte preservation of independently verified, pinned upstream source is not test authorship; keep its existing tests and templates unchanged and do not run them. ",
        "Actual builds are permitted, not required by default. ",
        "Build only a requested artifact or the smallest target needed to run a specific authorized case against the final source. ",
        "Choose the case and observable result first; reuse current artifacts or a narrower renderer, script or component when it reaches the affected consumer. ",
        "Do not run cargo build or another build as a compilation check, or build the full CLI and host just because prompts or Rust files changed. ",
        "Before retrying a failed build, confirm the target is still necessary. ",
        "Formatting that rewrites files, editing and benchmarks remain allowed; no operation may execute a prohibited workload. ",
        "Running the changed code on a real case with a throwaway script or program is neither a test nor a validation check and remains allowed. ",
        "Preserve permissions and built-in safeguards.\n",
        "Follow the base instructions for validation authorization, retry, evidence, and completion rules.\n",
        "There is no validation attempt cap. ",
        "Explicit user restrictions still apply. ",
        "Consume already-running work through its owner without launching duplicates.\n",
        "</validation_mode>\n",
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

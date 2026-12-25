//! Owns the configured and personality guidance the model is given.

use codex_features::Feature;
use codex_protocol::protocol::TurnContextItem;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(super) struct DeveloperGuidance {
    pub(super) developer_sections: Vec<String>,
    // Settings and world state have typed baselines and dedicated diff protocols. Fragment
    // receipts intentionally cover only unstructured prompt material that cannot otherwise be
    // compared safely.
    pub(super) stable_developer_sections: Vec<String>,
}

pub(super) fn developer_guidance(
    sess: &Session,
    turn_context: &TurnContext,
    represented_context: Option<&TurnContextItem>,
    retractable: &[&str],
) -> DeveloperGuidance {
    let mut developer_sections = Vec::<String>::with_capacity(8);
    let mut stable_developer_sections = Vec::<String>::with_capacity(4);
    let projected_instructions = turn_context
        .developer_instructions
        .as_deref()
        .map(crate::context::desktop_instructions::project);
    let configured_developer_instructions =
        crate::stable_context::configured_developer_instructions_sections(
            projected_instructions
                .as_deref()
                .filter(|instructions| !instructions.is_empty()),
        );

    // A lone removal marker is injected only when history still shows the slot
    // present; otherwise it retracts nothing. Fragment digests still include
    // it, which keeps change detection on later turns exact.
    if !crate::stable_context::is_redundant_retraction(
        &configured_developer_instructions,
        retractable,
    ) {
        developer_sections.extend(configured_developer_instructions.iter().cloned());
    }
    stable_developer_sections.extend(configured_developer_instructions.iter().cloned());

    // No root-orchestration developer block: every clause it carried is
    // already stated once by the base instructions (batching and dependency
    // sequencing, shared-state serialization, resuming yielded commands,
    // caller updates without unrelated refactors, validation reuse, scoped
    // clippy) or by the exec tool description that the model reads while
    // authoring the call. A second, differently worded copy at a different
    // authority level is work the model has to redo every generation.
    if sess.features.enabled(Feature::Personality) {
        let rendered_personality = turn_context
            .personality
            .and_then(|personality| {
                crate::context_manager::updates::render_personality(turn_context, personality)
            });
        // Catalog text can change under the same model slug and personality.
        // Track effective text, not a one-time reset, in the accepted receipt.
        stable_developer_sections.extend(rendered_personality.iter().cloned());
        if let Some(personality_message) = rendered_personality.or_else(|| {
            crate::context_manager::updates::build_personality_update_item(
                represented_context,
                turn_context,
                true,
            )
        }) {
            developer_sections.push(personality_message);
        }
    }
    DeveloperGuidance {
        developer_sections,
        stable_developer_sections,
    }
}

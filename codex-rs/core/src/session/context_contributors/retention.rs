//! Owns keeping a contributor's earlier context while the contributor is unavailable.

use codex_extension_api::PromptSlot;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ContextFragmentDigest;

use super::ContributionScope;
use super::RenderedFragment;
use super::digest_context_fragments;
use crate::context_manager::ContextManager;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// Returns nothing when no accepted contribution under `prefix` is known.
pub(super) fn retained_contributions(
    prefix: &str,
    scope: ContributionScope,
    retention_digests: Option<&[ContextFragmentDigest]>,
    retained_history: &ContextManager,
    turn_context: &TurnContext,
) -> Vec<RenderedFragment> {
    let mut retained_contributions = Vec::new();
    for digest in retention_digests
        .into_iter()
        .flatten()
        .filter(|digest| digest.key.starts_with(prefix))
    {
        let Some(index) = digest
            .key
            .rsplit(':')
            .next()
            .and_then(|index| index.parse::<usize>().ok())
        else {
            continue;
        };
        let marker = format!("<turn_context_contribution index=\"{index}\">");
        let retained = retained_history
            .raw_items()
            .iter()
            .rev()
            .filter(|item| {
                crate::stable_context::is_trusted_stable_context_item(item)
                    && (scope == ContributionScope::Thread
                        || item.turn_id() == Some(turn_context.sub_id.as_str()))
            })
            .find_map(|item| {
                let ResponseItem::Message { role, content, .. } = item else {
                    return None;
                };
                let slot = match role.as_str() {
                    "developer" => PromptSlot::SeparateDeveloper,
                    "user" => PromptSlot::ContextualUser,
                    _ => return None,
                };
                content.iter().find_map(|part| match part {
                    codex_protocol::models::ContentItem::InputText { text }
                        if text.starts_with(&marker)
                            && digest_context_fragments(
                                &Session::build_context_contribution_items_from_rendered_fragments(
                                    vec![(slot, text.clone())],
                                ),
                            )[0].digest == digest.digest =>
                    {
                        Some((slot, text.clone()))
                    }
                    _ => None,
                })
            });
        let (slot, text) = retained.unwrap_or_else(|| (PromptSlot::SeparateDeveloper,
            crate::stable_context::turn_contribution_text(index,
                "Source temporarily unavailable and its prior body is no longer retained. This is not successful deletion; do not infer the missing instructions.")));
        retained_contributions.push((digest.key.clone(), slot, text));
    }
    retained_contributions
}

//! Owns the identity of each context fragment shown to the model.

use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ContextFragmentDigest;
use sha2::Digest;
use sha2::Sha256;

use crate::session::context_contributors::RenderedFragment;
use crate::session::context_contributors::digest_context_fragments;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// Digests every fragment, sorted by key. The rollout stores them.
pub(super) fn fingerprint_fragments(
    stable_items: &[ResponseItem],
    turn_context: &TurnContext,
    rendered_permissions: Option<&String>,
    rendered_turn_context_fragments: &[RenderedFragment],
) -> Vec<ContextFragmentDigest> {
    let mut fragment_digests = digest_context_fragments(stable_items);
    fragment_digests.push(ContextFragmentDigest {
        key: "builtin-inclusion".into(),
        digest: hex::encode(Sha256::digest([
            u8::from(turn_context.config.include_permissions_instructions),
            u8::from(turn_context.config.include_environment_context),
        ])),
    });
    if let Some(permissions) = rendered_permissions
        && let Some(item) = crate::context_manager::updates::build_developer_update_item(vec![
            permissions.clone(),
        ])
    {
        let mut digest = digest_context_fragments(&[item]).remove(0);
        digest.key = "rendered-permissions".to_string();
        fragment_digests.push(digest);
    }
    fragment_digests.extend(
        rendered_turn_context_fragments
            .iter()
            .map(|(key, slot, text)| {
                let item = Session::build_context_contribution_items_from_rendered_fragments(
                    vec![(*slot, text.clone())],
                );
                let mut digest = digest_context_fragments(&item).remove(0);
                digest.key = key.clone();
                digest
            }),
    );
    // A timeout is not an authoritative empty snapshot. Keep the exact
    // earlier source identities so it cannot revoke or rename its neighbors.
    // Only exact same-scope retained bodies count as delivered; a digest alone
    // must never assert that an absent instruction survived replacement.
    fragment_digests.sort_by(|a, b| a.key.cmp(&b.key));
    fragment_digests
}

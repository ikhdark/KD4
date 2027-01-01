//! Owns polling the context contributors and rendering their fragments.

use super::*;

pub(super) mod collection;

const SOURCE_COUNT_FITS: &str = "context source count fits usize";

/// The fragment's identity across turns and its text.
pub(super) type RenderedFragment = (String, String);

/// Part of the stored identity of every contribution.
const CONTRIBUTION_SCOPE: &str = "thread";

const CONTEXT_FRAGMENT_DIGEST_DOMAIN: &[u8] = b"codex.context-fragment.v1";

pub(super) fn digest_context_fragments(items: &[ResponseItem]) -> Vec<ContextFragmentDigest> {
    fn canonicalize(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(object) => {
                let sorted = object
                    .into_iter()
                    .filter(|(key, _)| key != "id" && key != "turn_id")
                    .map(|(key, value)| (key, canonicalize(value)))
                    .collect::<BTreeMap<_, _>>();
                serde_json::Value::Object(sorted.into_iter().collect())
            }
            serde_json::Value::Array(values) => {
                serde_json::Value::Array(values.into_iter().map(canonicalize).collect())
            }
            value => value,
        }
    }

    let mut occurrences = BTreeMap::<String, usize>::new();
    items
        .iter()
        .map(|item| {
            let mut value = serde_json::to_value(item).unwrap_or(serde_json::Value::Null);
            if let Some(object) = value.as_object_mut() {
                object.remove("id");
                object.remove("turn_id");
            }
            let category = value
                .get("type")
                .or_else(|| value.get("role"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    value
                        .as_object()
                        .and_then(|object| object.keys().next().cloned())
                })
                .unwrap_or_else(|| "item".to_string());
            let occurrence = occurrences.entry(category.clone()).or_default();
            let key = format!("{category}/{occurrence}");
            *occurrence += 1;
            let mut hasher = Sha256::new();
            hasher.update(CONTEXT_FRAGMENT_DIGEST_DOMAIN);
            hasher.update(key.as_bytes());
            if let Ok(encoded) = serde_json::to_vec(&canonicalize(value)) {
                hasher.update(encoded);
            }
            ContextFragmentDigest {
                key,
                digest: hex::encode(hasher.finalize()),
            }
        })
        .collect()
}

#[expect(
    clippy::expect_used,
    reason = "context source identities must fit usize; overflow must fail rather than alias a different contributor"
)]
pub(super) fn context_contribution_index(producer: usize, fragment: usize) -> usize {
    // Cantor pairing is injective; source identity cannot shift when another
    // contributor adds one or an earlier fragment fails admission.
    let sum = producer
        .checked_add(fragment)
        .expect(SOURCE_COUNT_FITS);
    let pair = sum
        .checked_mul(sum + 1)
        .expect(SOURCE_COUNT_FITS)
        / 2
        + fragment;
    // Always odd: the even half belonged to turn-scoped context, and stored
    // threads already carry these numbers.
    pair.checked_mul(2)
        .and_then(|value| value.checked_add(1))
        .expect("context source identity fits usize")
}

fn rendered_context_contribution_bytes(text: String, turn_id: &str) -> usize {
    // Each fragment is charged for its own message and turn ID. Grouping
    // fragments later can only reduce this conservative charge.
    let mut items =
        Session::build_context_contribution_items_from_rendered_fragments(vec![text]);
    items.iter_mut().fold(0usize, |total, item| {
        item.set_turn_id_if_missing(turn_id);
        let token_bytes = codex_utils_string::approx_bytes_for_tokens(
            usize::try_from(crate::context_manager::estimate_item_token_count(item).max(1))
                .unwrap_or(usize::MAX),
        );
        let serialized_bytes = serde_json::to_vec(item)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        total.saturating_add(token_bytes.max(serialized_bytes))
    })
}

pub(super) fn take_prompt_fragment_with_identity(
    rendered: &str,
    budget: &mut ModelContextBudget,
    turn_id: &str,
    contribution_index: usize,
) -> Option<String> {
    // Charge each fragment as its own normal message, including its envelope and turn ID.
    // Grouping fragments into fewer messages later can only reduce this conservative charge.
    let identify = |text: &str| crate::stable_context::turn_contribution_text(contribution_index, text);
    let message_bytes =
        |text: &str| rendered_context_contribution_bytes(identify(text), turn_id);
    let text = budget.clone().take(rendered)?;
    let charge = message_bytes(&text);
    if budget.try_take_bytes(charge) {
        return Some(identify(&text));
    }

    // Preserve the existing bounded head/tail truncation when the envelope leaves less room.
    let mut lower = 1;
    let mut upper = budget.remaining_bytes().saturating_sub(1);
    let mut admitted = None;
    while lower <= upper {
        let middle = lower + (upper - lower) / 2;
        let Some(text) = budget.clone().take_up_to(rendered, middle) else {
            lower = middle + 1;
            continue;
        };
        let charge = message_bytes(&text);
        if charge <= budget.remaining_bytes() {
            admitted = Some((text, charge));
            lower = middle + 1;
        } else {
            upper = middle - 1;
        }
    }
    let (text, charge) = admitted?;
    budget
        .try_take_bytes(charge)
        .then(|| identify(&text))
}

impl Session {
    pub(super) fn build_context_contribution_items_from_rendered_fragments(
        rendered_fragments: Vec<String>,
    ) -> Vec<ResponseItem> {
        crate::context_manager::updates::build_developer_update_item(rendered_fragments).into_iter().collect()
    }
}

use super::*;
use codex_extension_api::PromptFragment;
use codex_extension_api::TurnContextContributionInput;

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
pub(super) fn context_contribution_index(producer: usize, fragment: usize, thread: bool) -> usize {
    // Cantor pairing is injective; source identity cannot shift when another
    // contributor times out or an earlier fragment fails admission.
    let sum = producer
        .checked_add(fragment)
        .expect("context source count fits usize");
    let pair = sum
        .checked_mul(sum + 1)
        .expect("context source count fits usize")
        / 2
        + fragment;
    pair.checked_mul(2)
        .and_then(|value| value.checked_add(usize::from(thread)))
        .expect("context source identity fits usize")
}

pub(super) fn rendered_context_contribution_bytes(slot: PromptSlot, text: String, turn_id: &str) -> usize {
    // Each fragment is charged for its own message and turn ID. Grouping
    // fragments later can only reduce this conservative charge.
    let mut items =
        Session::build_context_contribution_items_from_rendered_fragments(vec![(slot, text)]);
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
    fragment: PromptFragment,
    budget: &mut ModelContextBudget,
    turn_id: &str,
    contribution_index: Option<usize>,
) -> Option<(PromptSlot, String)> {
    let rendered = fragment.text().to_string();
    let slot = fragment.slot();
    if slot == PromptSlot::SeparateDeveloper && rendered.is_empty() {
        return None;
    }
    // Charge each fragment as its own normal message, including its envelope and turn ID.
    // Grouping fragments into fewer messages later can only reduce this conservative charge.
    let identify = |text: &str| {
        contribution_index.map_or_else(
            || text.to_string(),
            |index| crate::stable_context::turn_contribution_text(index, text),
        )
    };
    let message_bytes =
        |text: &str| rendered_context_contribution_bytes(slot, identify(text), turn_id);
    if slot == PromptSlot::DeveloperPolicy {
        return budget
            .try_take_bytes(message_bytes(&rendered))
            .then(|| (slot, identify(&rendered)));
    }
    let text = budget.clone().take(&rendered)?;
    let charge = message_bytes(&text);
    if budget.try_take_bytes(charge) {
        return Some((slot, identify(&text)));
    }

    // Preserve the existing bounded head/tail truncation when the envelope leaves less room.
    let mut lower = 1;
    let mut upper = budget.remaining_bytes().saturating_sub(1);
    let mut admitted = None;
    while lower <= upper {
        let middle = lower + (upper - lower) / 2;
        let Some(text) = budget.clone().take_up_to(&rendered, middle) else {
            lower = middle + 1;
            continue;
        };
        if slot == PromptSlot::SeparateDeveloper && text.is_empty() {
            lower = middle + 1;
            continue;
        }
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
        .then(|| (slot, identify(&text)))
}

fn push_rendered_prompt_fragment(
    slot: PromptSlot,
    text: String,
    developer_sections: &mut Vec<String>,
    contextual_user_sections: &mut Vec<String>,
    separate_developer_sections: &mut Vec<String>,
) {
    match slot {
        PromptSlot::DeveloperPolicy | PromptSlot::DeveloperCapabilities => {
            developer_sections.push(text);
        }
        PromptSlot::ContextualUser => {
            contextual_user_sections.push(text);
        }
        PromptSlot::SeparateDeveloper => {
            separate_developer_sections.push(text);
        }
    }
}

impl Session {
    pub(super) async fn poll_thread_context_contributors(
        &self,
        estimate: bool,
    ) -> Vec<Option<Vec<PromptFragment>>> {
        // Poll contributors concurrently, but yield their fragments in registration order.
        let mut pending = FuturesOrdered::new();
        let deadline = tokio::time::Instant::now() + EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
        for (contributor_index, contributor) in self
            .services
            .extensions
            .context_contributors()
            .iter()
            .enumerate()
        {
            let contribution = if estimate {
                contributor.estimate_thread_context(
                    &self.services.session_extension_data,
                    &self.services.thread_extension_data,
                )
            } else {
                contributor.contribute_thread_context(
                    &self.services.session_extension_data,
                    &self.services.thread_extension_data,
                )
            };
            pending.push_back(async move {
                match tokio::time::timeout_at(deadline, contribution).await {
                    Ok(fragments) if fragments.iter().any(PromptFragment::is_unavailable) => None,
                    Ok(fragments) => Some(fragments),
                    Err(_) => {
                        warn!(target: "codex_core::session",
                            contributor_index,
                            scope = "thread",
                            timeout = ?EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT,
                            "extension context contributor timed out; omitting its fragments"
                        );
                        None
                    }
                }
            });
        }

        let mut fragments = Vec::new();
        while let Some(contributed_fragments) = pending.next().await {
            fragments.push(contributed_fragments);
        }
        fragments
    }

    pub(super) async fn poll_turn_context_contributors(
        &self,
        turn_context: &TurnContext,
        estimate: bool,
    ) -> Vec<Option<Vec<PromptFragment>>> {
        // Poll contributors concurrently, but yield their fragments in registration order.
        let mut pending = FuturesOrdered::new();
        let deadline = tokio::time::Instant::now() + EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT;
        for (contributor_index, contributor) in self
            .services
            .extensions
            .context_contributors()
            .iter()
            .enumerate()
        {
            let input = TurnContextContributionInput {
                thread_id: self.thread_id(),
                turn_id: turn_context.sub_id.as_str(),
                session_store: &self.services.session_extension_data,
                thread_store: &self.services.thread_extension_data,
                turn_store: turn_context.extension_data.as_ref(),
                model_context_window: turn_context.model_context_window(),
            };
            let contribution = if estimate {
                contributor.estimate_turn_context(input)
            } else {
                contributor.contribute_turn_context(input)
            };
            pending.push_back(async move {
                match tokio::time::timeout_at(deadline, contribution).await {
                    Ok(fragments) if fragments.iter().any(PromptFragment::is_unavailable) => None,
                    Ok(fragments) => Some(fragments),
                    Err(_) => {
                        warn!(target: "codex_core::session",
                            contributor_index,
                            scope = "turn",
                            timeout = ?EXTENSION_CONTEXT_CONTRIBUTOR_TIMEOUT,
                            "extension context contributor timed out; omitting its fragments"
                        );
                        None
                    }
                }
            });
        }

        let mut fragments = Vec::new();
        while let Some(contributed_fragments) = pending.next().await {
            fragments.push(contributed_fragments);
        }
        fragments
    }


    pub(super) fn build_context_contribution_items_from_rendered_fragments(
        rendered_fragments: Vec<(PromptSlot, String)>,
    ) -> Vec<ResponseItem> {
        let mut developer_sections = Vec::new();
        let mut contextual_user_sections = Vec::new();
        let mut separate_developer_sections = Vec::new();
        for (slot, text) in rendered_fragments {
            push_rendered_prompt_fragment(
                slot,
                text,
                &mut developer_sections,
                &mut contextual_user_sections,
                &mut separate_developer_sections,
            );
        }

        let mut items = Vec::with_capacity(3);
        if let Some(developer_message) =
            crate::context_manager::updates::build_developer_update_item(developer_sections)
        {
            items.push(developer_message);
        }
        for section in separate_developer_sections {
            if let Some(developer_message) =
                crate::context_manager::updates::build_developer_update_item(vec![section])
            {
                items.push(developer_message);
            }
        }
        if let Some(contextual_user_message) =
            crate::context_manager::updates::build_contextual_user_message(contextual_user_sections)
        {
            items.push(contextual_user_message);
        }
        items
    }
}

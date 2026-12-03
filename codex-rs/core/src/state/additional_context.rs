use crate::context::AdditionalContextDeveloperFragment;
use crate::context::AdditionalContextUserFragment;
use crate::context::ContextualUserFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind;
use indexmap::IndexMap;
use indexmap::IndexSet;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

const ADDITIONAL_CONTEXT_AGGREGATE_BYTE_BUDGET: usize = 160_000;
const ADDITIONAL_CONTEXT_MAX_ITEMS: usize = 256;
const CONTROL_BYTES: usize = 1024;
const RECOVERY_SOURCE: &str = "__codex_additional_context_recovery__";
const TOMBSTONE: &str = "This source's previous additional-context value is obsolete (previous_value_obsolete=\"true\"). It is no longer available; do not treat earlier values from this source as current. Any replacement follows separately.";
const ADDITIONAL_CONTEXT_RESET_SOURCE: &str = "__codex_additional_context_reset__";
const ADDITIONAL_CONTEXT_RESET: &str = "Additional context snapshot replaced. All previously supplied additional context values are obsolete (previous_value_obsolete=\"true\"). Only additional-context entries following this reset in the current update remain available. Do not infer omitted values from earlier messages.";

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AdditionalContextStore {
    values: Arc<IndexMap<String, AdditionalContextEntry>>,
    #[serde(default)]
    delivered_keys: IndexSet<String>,
    delivery_invalidated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_reset: Option<AdditionalContextKind>,
    #[serde(default)]
    legacy: Arc<Vec<ResponseItem>>,
}

impl AdditionalContextStore {
    pub(crate) fn is_current(&self, values: &IndexMap<String, AdditionalContextEntry>) -> bool {
        self.values.iter().eq(values.iter())
            && !self.delivery_invalidated
            && self.history_reset.is_none()
            && self.legacy.is_empty()
    }

    pub(crate) fn from_legacy_history(history: &[ResponseItem]) -> Self {
        Self {
            legacy: Arc::new(EffectiveContext::from_history(history).application_items(history)),
            ..Self::default()
        }
    }

    pub(crate) fn restore(value: &serde_json::Value, history: &[ResponseItem]) -> Option<Self> {
        let mut state = Self::deserialize(value).ok()?;
        Self::validate_application_context(&state.values).ok()?;
        if let Some(delivered) = value.get("delivered") {
            // Earlier version-1 records duplicated each acknowledged value.
            let delivered =
                IndexMap::<String, AdditionalContextEntry>::deserialize(delivered).ok()?;
            for (key, entry) in delivered {
                if state.values.get(&key) != Some(&entry) {
                    return None;
                }
                state.delivered_keys.insert(key);
            }
            // Apply whole-snapshot admission once for an older checkpoint.
            state.delivery_invalidated = true;
        }
        if state
            .delivered_keys
            .iter()
            .any(|key| !state.values.contains_key(key))
        {
            return None;
        }
        let effective = EffectiveContext::from_history(history);
        if !state.legacy.is_empty() {
            state.legacy = Arc::new(
                EffectiveContext::from_history(&state.legacy)
                    .application_items(&state.legacy)
                    .into_iter()
                    .filter_map(|mut item| {
                        let ResponseItem::Message { id, content, .. } = &mut item else {
                            return None;
                        };
                        let before = content.len();
                        content.retain(|part| {
                            matches!(part, ContentItem::InputText { text }
                                if effective.contains(AdditionalContextKind::Application, text))
                        });
                        if content.len() != before {
                            *id = None;
                        }
                        (!content.is_empty()).then_some(item)
                    })
                    .collect(),
            );
        }
        state.reconcile_effective(&effective);
        Some(state)
    }

    /// Select clipped and non-inline sources using the same snapshot admission
    /// as merge. Reserve one bounded directory if any originals are omitted.
    pub(crate) fn recovery_sources(
        values: &IndexMap<String, AdditionalContextEntry>,
    ) -> Vec<String> {
        if plan_snapshot(values, false).1.is_empty() {
            return Vec::new();
        }
        plan_snapshot(values, true).1.into_iter().cloned().collect()
    }

    pub(crate) fn insert_recovery_notice(
        values: &mut IndexMap<String, AdditionalContextEntry>,
        notice: String,
    ) {
        let mut key = RECOVERY_SOURCE.to_string();
        for index in 0.. {
            if !values.contains_key(&key) {
                break;
            }
            key = format!("{RECOVERY_SOURCE}{index}");
        }
        values.shift_insert(
            0,
            key,
            AdditionalContextEntry {
                value: notice,
                kind: AdditionalContextKind::Untrusted,
            },
        );
    }

    /// Reject a policy update atomically rather than silently dropping its middle
    /// or accepting only some of its application sources.
    pub(crate) fn validate_application_context(
        values: &IndexMap<String, AdditionalContextEntry>,
    ) -> Result<(), String> {
        let mut bytes = 2usize;
        let mut count = 0usize;
        for (key, entry) in values
            .iter()
            .filter(|(_, entry)| entry.kind == AdditionalContextKind::Application)
        {
            count += 1;
            // Raw content is a lower bound on its escaped wire size.
            let entry_bytes = if entry.value.len() > ADDITIONAL_CONTEXT_AGGREGATE_BYTE_BUDGET {
                entry.value.len()
            } else {
                serialized_item_bytes(&render_entry(key, entry)) + 1
            };
            bytes = bytes.saturating_add(entry_bytes);
        }
        // Reserve one reset/rejection notice for replacing an older snapshot.
        if count >= ADDITIONAL_CONTEXT_MAX_ITEMS
            || bytes > ADDITIONAL_CONTEXT_AGGREGATE_BYTE_BUDGET - 2 * CONTROL_BYTES
        {
            return Err(format!(
                "Application policy update rejected: {bytes} serialized bytes across {count} fragments exceed the whole-policy allowance. Previous application policy is unchanged."
            ));
        }
        Ok(())
    }
    /// Compaction must install application policy without waiting for a client
    /// resend. Reuse normal bounded admission for the authoritative snapshot.
    pub(crate) fn application_context_for_replacement(
        &self,
        history: &[ResponseItem],
    ) -> Vec<ResponseItem> {
        let effective = EffectiveContext::from_history(history);
        if !self.legacy.is_empty() {
            // Legacy snapshots did not declare an admission budget. Do not
            // silently discard policy while narrowing replay to relevant parts.
            return self
                .legacy
                .iter()
                .cloned()
                .filter_map(|mut item| {
                    let ResponseItem::Message { id, content, .. } = &mut item else {
                        return None;
                    };
                    let before = content.len();
                    content.retain(|part| {
                        matches!(part, ContentItem::InputText { text }
                        if !effective.contains(AdditionalContextKind::Application, text))
                    });
                    if content.len() != before {
                        // A partial copy may coexist with the original history ID.
                        *id = None;
                    }
                    (!content.is_empty()).then_some(item)
                })
                .collect();
        }

        let current: Vec<_> = application_entries(&self.values)
            .map(|(key, entry)| render_entry(key, entry))
            .collect();
        let current_labels: std::collections::HashSet<_> = current
            .iter()
            .filter_map(|item| {
                input_text(item).and_then(|text| source_and_body(text).map(|(source, _)| source))
            })
            .collect();
        let obsolete = effective
            .application
            .keys()
            .any(|key| !current_labels.contains(key));
        let mut retained = Vec::new();
        if obsolete {
            retained.push(control_item(
                ADDITIONAL_CONTEXT_RESET_SOURCE,
                ADDITIONAL_CONTEXT_RESET,
                AdditionalContextKind::Application,
            ));
        }
        retained.extend(current.into_iter().filter(|item| {
            obsolete
                || !input_text(item).is_some_and(|text| {
                    effective.contains(AdditionalContextKind::Application, text)
                })
        }));
        retained.into_iter().map(ResponseItem::from).collect()
    }

    pub(crate) fn reconcile_history(&mut self, history: &[ResponseItem]) {
        self.reconcile_effective(&EffectiveContext::from_history(history));
    }

    fn reconcile_effective(&mut self, effective: &EffectiveContext<'_>) {
        let before = self.delivered_keys.len();
        self.delivered_keys.retain(|key| {
            let Some(entry) = self.values.get(key) else {
                return false;
            };
            let item = render_entry(key, entry);
            input_text(&item).is_some_and(|text| effective.contains(entry.kind, text))
        });
        self.delivery_invalidated |= self.delivered_keys.len() != before;
        self.history_reset = if self.legacy.is_empty()
            && (!effective.application.is_empty() || !effective.untrusted.is_empty())
        {
            let (desired, _) = plan_snapshot(&self.values, false);
            let desired = desired
                .values()
                .filter_map(input_text)
                .collect::<std::collections::HashSet<_>>();
            if effective.application.values().any(|(text, _, _)| !desired.contains(text)) {
                Some(AdditionalContextKind::Application)
            } else if effective.untrusted.values().any(|(text, _, _)| !desired.contains(text)) {
                Some(AdditionalContextKind::Untrusted)
            } else {
                None
            }
        } else {
            None
        };
    }

    pub(crate) fn merge(
        &mut self,
        values: IndexMap<String, AdditionalContextEntry>,
    ) -> Vec<ResponseInputItem> {
        if self.is_current(&values) {
            return Vec::new();
        }
        let (desired, _) = plan_snapshot(&values, false);
        let mut batch = WireBudget::batch();
        let mut fragments = Vec::new();
        let mut overflowed = self.history_reset.is_some();
        let needs_legacy_reset = !self.legacy.is_empty();
        if needs_legacy_reset && !overflowed {
            let reset = control_item(
                ADDITIONAL_CONTEXT_RESET_SOURCE,
                ADDITIONAL_CONTEXT_RESET,
                AdditionalContextKind::Application,
            );
            if batch.add(&reset) {
                fragments.push(reset);
            }
        }
        for key in self.delivered_keys.iter().take_while(|_| self.history_reset.is_none()) {
            let old = &self.values[key];
            if desired.contains_key(key.as_str()) && values[key].kind == old.kind {
                continue;
            }
            let tombstone = control_item(key, TOMBSTONE, old.kind);
            if !batch.add(&tombstone) {
                overflowed = true;
                break;
            }
            fragments.push(tombstone);
        }
        if !overflowed {
            for (key, item) in &desired {
                if self.delivered_keys.contains(*key) && self.values.get(*key) == values.get(*key) {
                    continue;
                }
                if !batch.add(item) {
                    overflowed = true;
                    break;
                }
                fragments.push(item.clone());
            }
        }
        let delivered = desired.keys().map(|key| (*key).to_string()).collect();
        if overflowed {
            // An overlarge delta or obsolete history whose sources are no
            // longer tracked needs a reset and bounded replay.
            let kind = if needs_legacy_reset
                || self.history_reset == Some(AdditionalContextKind::Application)
                || desired.keys().any(|key| values[*key].kind == AdditionalContextKind::Application)
                || self
                    .delivered_keys
                    .iter()
                    .any(|key| self.values[key].kind == AdditionalContextKind::Application)
            {
                AdditionalContextKind::Application
            } else {
                AdditionalContextKind::Untrusted
            };
            fragments = desired.into_values().collect();
            if fragments.len() == ADDITIONAL_CONTEXT_MAX_ITEMS
                && let Some(shared) = fragments.windows(2).position(|pair| {
                    matches!(
                        pair,
                        [ResponseInputItem::Message { role: left, .. },
                         ResponseInputItem::Message { role: right, .. }] if left == right
                    )
                })
            {
                // Application entries precede untrusted entries, so a full
                // two-role snapshot has a pair with the same role. Leave room
                // for the reset by combining that pair without changing content,
                // authority, or chronology.
                if let ResponseInputItem::Message { content: tail, .. } =
                    fragments.remove(shared + 1)
                    && let ResponseInputItem::Message { content: head, .. } = &mut fragments[shared]
                {
                    head.extend(tail);
                }
            }
            fragments.insert(
                0,
                control_item(
                    ADDITIONAL_CONTEXT_RESET_SOURCE,
                    ADDITIONAL_CONTEXT_RESET,
                    kind,
                ),
            );
        }
        self.legacy = Arc::default();
        self.values = Arc::new(values);
        self.delivered_keys = delivered;
        self.delivery_invalidated = false;
        self.history_reset = None;
        fragments
    }
}

fn application_entries(
    values: &IndexMap<String, AdditionalContextEntry>,
) -> impl Iterator<Item = (&String, &AdditionalContextEntry)> {
    values
        .iter()
        .filter(|(_, entry)| entry.kind == AdditionalContextKind::Application)
}

fn plan_snapshot(
    values: &IndexMap<String, AdditionalContextEntry>,
    reserve_notice: bool,
) -> (IndexMap<&str, ResponseInputItem>, Vec<&String>) {
    let mut budget = WireBudget {
        remaining: ADDITIONAL_CONTEXT_AGGREGATE_BYTE_BUDGET
            - 2
            - CONTROL_BYTES
            - if reserve_notice { CONTROL_BYTES } else { 0 },
        slots: ADDITIONAL_CONTEXT_MAX_ITEMS - usize::from(reserve_notice),
    };
    let mut selected = IndexMap::new();
    let mut omitted = Vec::new();
    for (key, entry) in application_entries(values).chain(
        values
            .iter()
            .filter(|(_, entry)| entry.kind == AdditionalContextKind::Untrusted),
    ) {
        // Refusal here avoids copying or escaping raw values that cannot fit.
        if budget.slots == 0
            || entry.value.len() > budget.remaining
            || (entry.kind == AdditionalContextKind::Untrusted
                && AdditionalContextUserFragment::value_requires_recovery(&entry.value))
        {
            omitted.push(key);
            continue;
        }
        let item = render_entry(key, entry);
        if budget.add(&item) {
            selected.insert(key.as_str(), item);
        } else {
            omitted.push(key);
        }
    }
    (selected, omitted)
}

fn render_entry(key: &str, entry: &AdditionalContextEntry) -> ResponseInputItem {
    control_item(key, &entry.value, entry.kind)
}

fn control_item(key: &str, value: &str, kind: AdditionalContextKind) -> ResponseInputItem {
    let (role, text) = match kind {
        AdditionalContextKind::Untrusted => (
            "user",
            AdditionalContextUserFragment::render_value(key, value),
        ),
        AdditionalContextKind::Application => (
            "developer",
            AdditionalContextDeveloperFragment::render_value(key, value),
        ),
    };
    ResponseInputItem::Message {
        role: role.into(),
        content: vec![ContentItem::InputText { text }],
        phase: None,
    }
}

fn input_text(item: &ResponseInputItem) -> Option<&str> {
    match item {
        ResponseInputItem::Message { content, .. } => match content.first()? {
            ContentItem::InputText { text } => Some(text),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Default)]
struct EffectiveContext<'a> {
    application: HashMap<&'a str, (&'a str, usize, usize)>,
    untrusted: HashMap<&'a str, (&'a str, usize, usize)>,
}

impl<'a> EffectiveContext<'a> {
    fn from_history(history: &'a [ResponseItem]) -> Self {
        let mut result = Self::default();
        for (item_index, item) in history.iter().enumerate() {
            let ResponseItem::Message { role, content, .. } = item else {
                continue;
            };
            let is_developer = role == "developer";
            if !is_developer
                && (role != "user"
                    || item
                        .id()
                        .is_some_and(|id| crate::event_mapping::is_user_input_item_id(id.as_str())))
            {
                continue;
            }
            for (part_index, part) in content.iter().enumerate() {
                let ContentItem::InputText { text } = part else {
                    continue;
                };
                let Some((source, body)) = source_and_body(text) else {
                    continue;
                };
                let valid = if is_developer {
                    AdditionalContextDeveloperFragment::matches_text(text)
                } else {
                    AdditionalContextUserFragment::matches_text(text)
                };
                if !valid {
                    continue;
                }
                if source == ADDITIONAL_CONTEXT_RESET_SOURCE && body == ADDITIONAL_CONTEXT_RESET {
                    result.untrusted.clear();
                    if is_developer {
                        result.application.clear();
                    }
                    continue;
                }
                let map = if is_developer {
                    &mut result.application
                } else {
                    &mut result.untrusted
                };
                if body == TOMBSTONE {
                    map.remove(source);
                } else {
                    map.insert(source, (text, item_index, part_index));
                }
            }
        }
        result
    }

    fn contains(&self, kind: AdditionalContextKind, text: &str) -> bool {
        let Some((source, _)) = source_and_body(text) else {
            return false;
        };
        let map = match kind {
            AdditionalContextKind::Application => &self.application,
            AdditionalContextKind::Untrusted => &self.untrusted,
        };
        map.get(source)
            .is_some_and(|(latest, _, _)| *latest == text)
    }

    fn application_items(&self, history: &[ResponseItem]) -> Vec<ResponseItem> {
        let mut positions: Vec<_> = self
            .application
            .values()
            .map(|(_, item, part)| (*item, *part))
            .collect();
        positions.sort_unstable();
        positions
            .chunk_by(|left, right| left.0 == right.0)
            .filter_map(|parts| {
                let ResponseItem::Message {
                    id,
                    role,
                    content,
                    phase,
                    internal_chat_message_metadata_passthrough,
                } = &history[parts.first()?.0]
                else {
                    return None;
                };
                Some(ResponseItem::Message {
                    // A narrowed copy may coexist with the original message.
                    id: (parts.len() == content.len()).then(|| id.clone()).flatten(),
                    role: role.clone(),
                    content: parts
                        .iter()
                        .map(|(_, index)| content[*index].clone())
                        .collect(),
                    phase: phase.clone(),
                    internal_chat_message_metadata_passthrough:
                        internal_chat_message_metadata_passthrough.clone(),
                })
            })
            .collect()
    }
}

fn source_and_body(text: &str) -> Option<(&str, &str)> {
    let text = text.trim();
    let (source, rest, open, close) =
        if let Some(rest) = text.strip_prefix("<application_context source=\"") {
            let (source, rest) = rest.split_once('"')?;
            (
                source,
                rest,
                " kind=\"application\">\n",
                "\n</application_context>",
            )
        } else {
            let (source, rest) = text
                .strip_prefix("<external_context source=\"")?
                .split_once('"')?;
            (
                source,
                rest,
                " kind=\"untrusted\">\n",
                "\n</external_context>",
            )
        };
    Some((source, rest.strip_prefix(open)?.strip_suffix(close)?))
}

struct WireBudget {
    remaining: usize,
    slots: usize,
}

impl WireBudget {
    fn batch() -> Self {
        Self {
            remaining: ADDITIONAL_CONTEXT_AGGREGATE_BYTE_BUDGET - 2,
            slots: ADDITIONAL_CONTEXT_MAX_ITEMS,
        }
    }

    fn add(&mut self, item: &ResponseInputItem) -> bool {
        if self.slots == 0 {
            return false;
        }
        let bytes = serialized_item_bytes(item) + 1;
        if bytes > self.remaining {
            return false;
        }
        self.remaining -= bytes;
        self.slots -= 1;
        true
    }
}

#[expect(
    clippy::expect_used,
    reason = "Additional context contains only text messages with infallible JSON serialization"
)]
fn serialized_item_bytes(item: &ResponseInputItem) -> usize {
    struct ByteCounter(usize);

    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // These messages contain only strings and InputText, whose JSON serialization
    // is infallible. Count actual escaping instead of assuming a fixed envelope.
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, item)
        .expect("additional-context text messages are serializable");
    counter.0
}

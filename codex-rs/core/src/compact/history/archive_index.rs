//! Address the exact public items and image parts already held in a compaction archive.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_tool_artifacts::ToolOutputSelector;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

#[derive(Clone, Serialize)]
struct Location {
    selector: ToolOutputSelector,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<ToolOutputSelector>,
}
type Occurrences<'a> = BTreeMap<&'a str, Vec<Location>>;
#[derive(Default, Serialize)]
struct TurnIndex<'a> {
    items: Occurrences<'a>,
    summarized_items: Occurrences<'a>,
    calls: Occurrences<'a>,
}
fn location(item: &ResponseItem, pointer: String) -> Location {
    let mut images = Vec::new();
    match item {
        ResponseItem::Message { content, .. } => {
            for (part, value) in content.iter().enumerate() {
                if matches!(value, ContentItem::InputImage { .. }) {
                    images.push(ToolOutputSelector::JsonPointer { pointer: format!("{pointer}/content/{part}") });
                }
            }
        }
        ResponseItem::FunctionCallOutput { output, .. } | ResponseItem::CustomToolCallOutput { output, .. } => {
            for (part, value) in output.content_items().unwrap_or_default().iter().enumerate() {
                if matches!(value, FunctionCallOutputContentItem::InputImage { .. }) {
                    images.push(ToolOutputSelector::JsonPointer { pointer: format!("{pointer}/output/{part}") });
                }
            }
        }
        _ => {}
    }
    Location { selector: ToolOutputSelector::JsonPointer { pointer }, images }
}
/// Occurrences are newest first within each collection. The same handoff may
/// have both an input and a summary locator; never conflate their positions.
pub(in crate::compact) fn index_archive(
    value: &mut Value,
    items: &[ResponseItem],
    summarized: &[&ResponseItem],
    omissions: &BTreeSet<(usize, usize)>,
) {
    let mut turns = BTreeMap::<&str, TurnIndex<'_>>::new();
    let mut omitted_images = Vec::new();
    for (index, item) in items.iter().enumerate().rev() {
        let turn_id = item.turn_id().unwrap_or_default();
        let item_id = item.id().map(codex_protocol::ResponseItemId::as_str).unwrap_or_default();
        let turn = turns.entry(turn_id).or_default();
        let entries = turn.items.entry(item_id).or_default();
        let entry = location(item, format!("/items/{index}"));
        for (ordinal, selector) in entry.images.iter().enumerate() {
            if omissions.contains(&(index, ordinal)) {
                omitted_images.push(json!({"turn_id":turn_id,"item_id":item_id,"occurrence":entries.len(),"ordinal":ordinal,"selector":selector}));
            }
        }
        if let Some(id) = super::unread_tail::compaction_output_call_id(item) {
            turn.calls.entry(id).or_default().push(entry.clone());
        }
        entries.push(entry);
    }
    for (index, &item) in summarized.iter().enumerate().rev() {
        let turn = turns.entry(item.turn_id().unwrap_or_default()).or_default();
        let entry = location(item, format!("/summarized_items/{index}"));
        if let Some(id) = super::unread_tail::compaction_output_call_id(item) {
            turn.calls.entry(id).or_default().push(entry.clone());
        }
        let item_id = item.id().map(codex_protocol::ResponseItemId::as_str).unwrap_or_default();
        turn.summarized_items.entry(item_id).or_default().push(entry);
    }
    if !turns.is_empty() { value["by_turn"] = json!(turns); }
    if !omitted_images.is_empty() { value["omitted_images"] = omitted_images.into(); }
}

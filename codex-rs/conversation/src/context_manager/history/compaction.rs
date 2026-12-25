//! Last-resort summarizer projection. Acknowledged sampling prefixes and
//! durable history must keep their original sequence of replacement notices.

use super::ContextManager;
use super::PreparedPromptInput;
use super::retirement::retired_reasoning_indices;
use crate::context::ContextualUserFragment;
use crate::context::world_state::SubagentsState;
use crate::plan_store::host_pins::HostPinSnapshot;
use crate::plan_store::PlanSamplingRevision;
use crate::stable_context::StableContextKind;
use crate::stable_context::SUBAGENTS_REMOVED;
use crate::stable_context::stable_content_sections;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::InputModality;
use std::collections::HashSet;
use std::sync::Arc;

impl ContextManager {
    pub fn preview_compaction_without_superseded_notices(
        mut self,
        modalities: &[InputModality],
    ) -> Option<(PreparedPromptInput, usize)> {
        let mut seen_pins = false;
        let mut seen_pin_revision = false;
        let mut seen_roster = false;
        let mut seen_repository = false;
        let mut omit = HashSet::new();
        let mut parts = Vec::new();
        for (index, item) in self.items.iter().enumerate().rev() {
            let ResponseItem::Message { role, content, .. } = item else { continue };
            match role.as_str() {
                "developer" => {
                    if let [ContentItem::InputText { text }] = content.as_slice()
                        && let Some(snapshot) = PlanSamplingRevision::host_pin_snapshot(text)
                    {
                        // A bare revision refers to the pins listed before it: keep both.
                        let superseded = match snapshot {
                            HostPinSnapshot::Pins => std::mem::replace(&mut seen_pins, true),
                            HostPinSnapshot::Revision => {
                                std::mem::replace(&mut seen_pin_revision, true) || seen_pins
                            }
                        };
                        if superseded {
                            omit.insert(index);
                        }
                    }
                }
                "user" => {
                    // Only trusted replacement sections. Keep the last value
                    // (including withdrawal), unrelated content and user input.
                    // Drain right to left so earlier ranges remain valid.
                    let mut removed = 0;
                    // A diff is not a replacement slot. Pin its nearest
                    // preceding body even when a later full body supersedes it.
                    if crate::stable_context::has_trusted_repository_diff(item) {
                        seen_repository = false;
                    }
                    for (part, kind, text) in stable_content_sections(item).into_iter().rev() {
                        let seen = match kind {
                            StableContextKind::Repository => &mut seen_repository,
                            StableContextKind::Environment
                                if text == SUBAGENTS_REMOVED || SubagentsState::matches_text(text) =>
                            {
                                &mut seen_roster
                            }
                            _ => continue,
                        };
                        if std::mem::replace(seen, true) {
                            removed += part.len();
                            parts.push((index, part));
                        }
                    }
                    if removed > 0 && removed == content.len() {
                        omit.insert(index);
                    }
                }
                _ => {}
            }
        }
        let superseded = parts.len() + omit.iter().filter(|&&index| {
            matches!(&self.items[index], ResponseItem::Message { role, .. } if role == "developer")
        }).count();
        if superseded == 0 {
            return None;
        }

        // Reasoning proofs address positions before any removals. Apply them
        // once here, never against shifted indexes in the private preview.
        if self.pressure_reasoning_retirement {
            omit.extend(retired_reasoning_indices(&self.items));
            self.set_pressure_reasoning_retirement(false);
        }
        let items = Arc::make_mut(&mut self.items);
        for (index, part) in parts {
            if let ResponseItem::Message { content, .. } = &mut items[index] {
                content.drain(part);
            }
        }
        let mut index = 0;
        items.retain(|_| {
            let keep = !omit.contains(&index);
            index += 1;
            keep
        });
        self.invalidate_prepared_history();
        Some((self.prepare_for_sampling_prompt(modalities), superseded))
    }
}

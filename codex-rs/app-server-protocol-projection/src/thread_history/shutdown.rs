//! Corrections can precede or follow End. Match the original incarnation,
//! never just a numeric handle that a later process can reuse.
use super::{ItemLocation, ThreadHistoryBuilder, ThreadItem};
use codex_app_server_protocol_types::CommandExecutionStatus;
use codex_protocol::items::ExecShutdownStatus;
use std::collections::HashMap;

type Key = (u32, String);

#[derive(Default)]
pub(super) struct CommandShutdowns {
    owners: HashMap<Key, ItemLocation>,
    observations: HashMap<Key, (ExecShutdownStatus, Option<String>)>,
}

impl CommandShutdowns {
    pub(super) fn rollback(&mut self, retained: usize) {
        self.owners.retain(|_, owner| owner.turn < retained);
    }
}

fn key(item: &ThreadItem) -> Option<Key> {
    let ThreadItem::CommandExecution {
        process_id: Some(id), output_metadata: Some(metadata), ..
    } = item else { return None };
    Some((id.parse().ok()?, metadata.incarnation.clone()?))
}

impl ThreadHistoryBuilder {
    pub(super) fn index_command_shutdown(&mut self, location: ItemLocation) {
        let Some(key) = key(self.item_at(location)) else { return };
        self.shutdown.owners.insert(key.clone(), location);
        self.apply_shutdown(&key, location);
    }

    pub(super) fn observe_command_shutdown(&mut self, row: &serde_json::Value) {
        if row["kind"] != ExecShutdownStatus::OBSERVATION { return; }
        let data = &row["data"];
        let (Some(id), Some(incarnation), Some(status)) = (
            data["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()),
            data["incarnation"].as_str(),
            data["shutdown"].as_str().and_then(ExecShutdownStatus::from_wire),
        ) else { return };
        let key = (id, incarnation.to_owned());
        let (previous, failure) = self.shutdown.observations.entry(key.clone()).or_insert((status, None));
        if previous.is_pending() { *previous = status; }
        if failure.is_none() { *failure = data["failure_cause"].as_str().map(str::to_owned); }
        if let Some(&location) = self.shutdown.owners.get(&key)
            && self.apply_shutdown(&key, location)
        {
            self.record_page_source(location.turn);
            if let Some(changes) = self.active_change_set.as_mut() {
                changes.changed_items.insert((location.turn, location.item));
            }
        }
    }

    fn apply_shutdown(&mut self, handle: &Key, location: ItemLocation) -> bool {
        let Some((shutdown, failure)) = self.shutdown.observations.get(handle) else { return false };
        let item = if location.turn == self.turns.len() {
            self.current_turn.as_mut().and_then(|pending| pending.turn.items.get_mut(location.item))
        } else {
            self.turns.get_mut(location.turn).and_then(|turn| turn.items.get_mut(location.item))
        };
        let Some(item) = item else { return false };
        if key(item).as_ref() != Some(handle) { return false; }
        let ThreadItem::CommandExecution { output_metadata: Some(metadata), status, .. } = item
            else { return false };
        if metadata.shutdown != Some(ExecShutdownStatus::ShutdownConfirmed) {
            metadata.shutdown = Some(*shutdown);
        }
        if metadata.failure_cause.is_none() { metadata.failure_cause.clone_from(failure); }
        metadata.search_no_match = false;
        metadata.outcome = None;
        if *status == CommandExecutionStatus::Completed {
            *status = CommandExecutionStatus::Failed;
        }
        true
    }
}

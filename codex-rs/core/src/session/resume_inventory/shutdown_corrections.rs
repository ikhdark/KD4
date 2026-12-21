//! Join owner corrections to existing terminal evidence only. Either the
//! command End or its shutdown correction can reach the writer first.
use super::{BTreeMap, ProcessHandles, RolloutItem, Value, json};
use crate::tools::context::ExecShutdownStatus;

#[derive(Default)]
pub(super) struct ShutdownCorrections {
    by_handle: BTreeMap<(u32, uuid::Uuid), (ExecShutdownStatus, Option<String>)>,
}

impl ShutdownCorrections {
    pub(super) fn observe(&mut self, item: &RolloutItem, handles: Option<&ProcessHandles>) {
        let RolloutItem::SessionDiagnostics(diagnostics) = item else { return };
        for row in &diagnostics.observations {
            if row["kind"] != crate::unified_exec::SHUTDOWN_OBSERVATION { continue; }
            let data = &row["data"];
            let (Some(id), Some(incarnation), Some(status)) = (
                data["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()),
                data["incarnation"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()),
                data["shutdown"].as_str().and_then(ExecShutdownStatus::from_wire),
            ) else { continue };
            let key = (id, incarnation);
            if handles.is_some_and(|handles| !handles.contains(&key)) {
                continue;
            }
            self.merge(key, status, &data["failure_cause"]);
        }
    }

    pub(super) fn observe_state(
        &mut self,
        handles: Option<&ProcessHandles>,
        id: Option<u32>,
        incarnation: Option<&str>,
        shutdown: Option<ExecShutdownStatus>,
        failure: Option<&str>,
    ) {
        let (Some(id), Some(incarnation), Some(status)) = (
            id, incarnation.and_then(|s| uuid::Uuid::parse_str(s).ok()), shutdown,
        ) else { return };
        let key = (id, incarnation);
        if handles.is_none_or(|handles| handles.contains(&key)) {
            self.merge(key, status, &json!(failure));
        }
    }

    // A shutdown observation never proves exit.
    pub(super) fn observe_terminal(&mut self, record: &Value) {
        let receipt = &record["terminal_receipt"];
        let Some(status) = receipt["shutdown"].as_str().and_then(ExecShutdownStatus::from_wire)
            else { return };
        if let Some(key) = super::process_records::durable_process_key(record) {
            self.merge(key, status, &receipt["failure_cause"]);
        }
    }

    fn merge(&mut self, key: (u32, uuid::Uuid), status: ExecShutdownStatus, cause: &Value) {
        let (prior, failure) = self.by_handle.entry(key).or_insert((status, None));
        if *prior != ExecShutdownStatus::ShutdownConfirmed {
            *prior = status;
        }
        if failure.is_none() {
            *failure = cause.as_str().map(str::to_owned);
        }
    }

    pub(super) fn apply(&self, record: &mut Value) {
        let Some(key) = super::process_records::process_key(record) else { return };
        if !record["terminal_receipt"].is_object() {
            if let Some((status, failure)) = self.by_handle.get(&key) {
                record["shutdown"] = json!(status);
                record["failure_cause"] = json!(failure);
            }
            return;
        }
        let receipt = &mut record["terminal_receipt"];
        if let Some((shutdown, failure)) = self.by_handle.get(&key) {
            if receipt["shutdown"].as_str().and_then(ExecShutdownStatus::from_wire)
                != Some(ExecShutdownStatus::ShutdownConfirmed)
            {
                receipt["shutdown"] = json!(shutdown);
            }
            if receipt["failure_cause"].is_null() && failure.is_some() {
                receipt["failure_cause"] = json!(failure);
            }
        }
        if !receipt["shutdown"].is_null() || !receipt["failure_cause"].is_null() {
            receipt["outcome"] = Value::Null;
            receipt["search_no_match"] = false.into();
        }
    }
}

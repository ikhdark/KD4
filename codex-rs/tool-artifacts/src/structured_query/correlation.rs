//! Owns linking an event to the previous one with the same correlation id in one source.

use std::collections::BTreeMap;

use codex_protocol::artifact::script_pages::serialized_len;
use serde_json::Value;

use super::MIB;
use super::Result;

#[derive(Default)]
pub(super) struct PreviousEvents {
    lag: BTreeMap<String, (Value, usize)>,
    lag_bytes: usize,
}

impl PreviousEvents {
    /// Remember `event` and attach its predecessor. Return whether it had one.
    pub(super) fn link(
        &mut self,
        pointer: &str,
        row: &Value,
        field_count: usize,
        event: &mut Value,
    ) -> Result<bool> {
        let mut paired = false;
        if let Some(id) = row
            .pointer(pointer)
            .filter(|id| !id.is_null() && !id.is_array() && !id.is_object())
        {
            let k = id.to_string();
            let cost = k.len() + serialized_len(event).map_err(|err| err.to_string())? + 512 + field_count * 128;
            let previous = self.lag.remove(&k);
            self.lag_bytes += cost;
            if let Some((_, n)) = &previous {
                self.lag_bytes -= n
            }
            if self.lag_bytes > 16 * MIB {
                return Err("correlation budget exceeded".into());
            }
            self.lag.insert(k, (event.clone(), cost));
            if let Some((prev, _)) = previous {
                paired = true;
                event["previous"] = prev
            }
        }
        Ok(paired)
    }
}

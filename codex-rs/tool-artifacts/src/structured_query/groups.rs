//! Owns the group counts of a query result.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;

use super::Fields;
use super::Result;
use super::err;

#[derive(Default)]
pub(super) struct Groups(BTreeMap<String, usize>);

impl Groups {
    pub(super) fn add(&mut self, by: &[String], fields: &Fields) -> Result<()> {
        let key = json!(by.iter().map(|k| &fields[k]).collect::<Vec<_>>()).to_string();
        if key.len() > 1024 || self.0.len() >= 1024 && !self.0.contains_key(&key) {
            return Err("group budget exceeded".into());
        }
        *self.0.entry(key).or_default() += 1;
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Vec<Value>> {
        self.0
            .into_iter()
            .map(|(key, count)| {
                Ok(json!({"key":serde_json::from_str::<Value>(&key).map_err(err)?,"count":count}))
            })
            .collect()
    }
}

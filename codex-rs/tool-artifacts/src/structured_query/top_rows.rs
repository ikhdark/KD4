//! Owns the highest-scoring rows of a query result.

use codex_protocol::artifact::script_pages::serialized_len;
use serde_json::Value;

use super::MIB;
use super::Result;

#[derive(Default)]
pub(super) struct TopRows {
    pub(super) top: Vec<(f64, Value)>,
    top_sizes: Vec<usize>,
    top_bytes: usize,
}

impl TopRows {
    pub(super) fn offer(&mut self, k: usize, x: f64, event: Value) -> Result<()> {
        let i = self.top.partition_point(|(score, _)| *score >= x);
        if i < k {
            self.top_sizes.insert(i, serialized_len(&event).map_err(|err| err.to_string())?);
            self.top_bytes += self.top_sizes[i];
            if self.top_sizes.len() > k {
                self.top_bytes -= self.top_sizes.pop().unwrap_or_default();
            }
            if self.top_bytes > MIB {
                return Err("top projections over 1 MiB".into());
            }
            self.top.insert(i, (x, event));
            self.top.truncate(k)
        }
        Ok(())
    }
}

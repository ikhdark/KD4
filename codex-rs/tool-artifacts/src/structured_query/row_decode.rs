//! Owns decoding one framed record into a row holding only the requested pointers.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde_json::Value;
use serde_json::json;
use serde_json::value::RawValue;

use super::Result;
use super::err;
use crate::structured::Format;

// Descend only through requested object keys. Leave unselected string payloads
// escaped and borrowed; indexes retain ordinary RFC6901 array semantics.
fn prune(raw: &RawValue, paths: &[&str]) -> Result<Value> {
    if paths.is_empty() {
        return Ok(Value::Null);
    }
    if !raw.get().starts_with('{') || paths.contains(&"") {
        return serde_json::from_str(raw.get()).map_err(err);
    }
    let map: BTreeMap<String, &RawValue> = serde_json::from_str(raw.get()).map_err(err)?;
    let mut out = json!({});
    for (key, value) in map {
        let part = format!("/{}", key.replace('~', "~0").replace('/', "~1"));
        let tail: Vec<_> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(&part))
            .filter(|p| p.is_empty() || p.starts_with('/'))
            .collect();
        if !tail.is_empty() {
            out[key] = prune(value, &tail)?;
        }
    }
    Ok(out)
}

pub(super) struct RowDecoder<'q> {
    format: Format,
    paths: &'q [&'q str],
    headers: Option<csv::StringRecord>,
}

impl<'q> RowDecoder<'q> {
    pub(super) fn new(format: Format, paths: &'q [&'q str]) -> Self {
        Self { format, paths, headers: None }
    }

    /// Whether a record can be left undecoded. Delimited projections still
    /// need their header.
    pub(super) fn can_skip(&self) -> bool {
        self.headers.is_some() || matches!(self.format, Format::Json | Format::Jsonl)
    }

    /// Return None for the record that named the columns. The inner error is a
    /// malformed row, which the query may tolerate.
    pub(super) fn decode(&mut self, buf: &[u8], begin: usize) -> Result<Option<Result<Value>>> {
        let raw = if begin == 0 {
            buf.strip_prefix(&[239, 187, 191]).unwrap_or(buf)
        } else {
            buf
        };
        let parsed = match self.format {
            Format::Json | Format::Jsonl => serde_json::from_slice::<&RawValue>(raw)
                .map_err(err)
                .and_then(|r| prune(r, self.paths)),
            Format::Csv | Format::Tsv => {
                let mut csv = csv::ReaderBuilder::new()
                    .has_headers(false)
                    .delimiter(if self.format == Format::Csv {
                        b','
                    } else {
                        b'\t'
                    })
                    .from_reader(raw);
                let row = csv
                    .records()
                    .next()
                    .ok_or("empty CSV record".to_string())
                    .and_then(|r| r.map_err(err));
                if let Some(h) = &self.headers {
                    let h: &csv::StringRecord = h;
                    row.and_then(|r| {
                        if r.len() != h.len() {
                            Err("wrong column count".into())
                        } else {
                            Ok(Value::Object(
                                h.iter()
                                    .zip(r.iter())
                                    .map(|(k, v)| (k.to_owned(), json!(v)))
                                    .collect(),
                            ))
                        }
                    })
                } else {
                    let h = row?;
                    if h.iter().collect::<BTreeSet<_>>().len() != h.len() {
                        return Err("duplicate CSV headers".into());
                    }
                    self.headers = Some(h);
                    return Ok(None);
                }
            }
        };
        Ok(Some(parsed))
    }
}

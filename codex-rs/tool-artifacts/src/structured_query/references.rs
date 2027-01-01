//! Owns how a query sees rollout records that their writer stored outside the rollout file.
//!
//! Such a record leaves a reference line. A query reads the record in its place, unless it asks for
//! the reference itself. Locators and pins always address the reference line.

use std::collections::BTreeSet;

use codex_rollout::PAYLOAD_REFERENCE_KIND;
use serde::{Deserialize, Serialize};

use super::predicate::{Patterns, Predicate};
use super::{MAX_SCAN_MIB, MIB, Query, Result, Source, err};
use crate::structured::Format;

const MAX_RECORD_BYTES: usize = 8 * MIB;
/// Only a reference has these. A query that names one asks for the references.
const REFERENCE_FIELDS: [&str; 3] = ["/payload/item_type", "/payload/sha256", "/payload/bytes"];
/// A reference repeats these from its record.
const ENVELOPE_FIELDS: [&str; 3] = ["/type", "/timestamp", "/format_version"];
/// One request can expand to tens of MiB, and a rollout holds one for each request.
const NEVER_OPENED: &str = "context_replay";

const OVER_SCAN_LIMIT: &str =
    "The records that these rollouts store outside their files take the query over its scan limit of 512 MiB. Filter on /type for the record types you need, or query fewer files at a time.";
const _: () = assert!(MAX_SCAN_MIB == 512);

/// What became of the references that the filter did not rule out by type or time.
/// An unresolved row keeps its reference fields, so most filters do not match it.
#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct References {
    resolved: usize,
    context_replay: usize,
    over_8_mib: usize,
    unavailable: usize,
}

impl References {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

pub(super) enum Row {
    /// The line itself: an ordinary record, or a reference left as it is.
    Line,
    Record(String),
    /// The filter rules the record out whatever its body holds.
    Excluded,
}

enum View {
    References,
    Envelopes,
    Records,
}

pub(super) struct ReferenceReader {
    view: View,
    opened: u64,
    pub(super) counts: References,
}

impl ReferenceReader {
    pub(super) fn new(query: &Query, paths: &BTreeSet<String>) -> Result<Self> {
        let named = |fields: &[&str], path: &String| fields.contains(&path.as_str());
        let filter = serde_json::to_string(&query.filter).map_err(err)?;
        let view = if query.format != Format::Jsonl
            || filter.contains(PAYLOAD_REFERENCE_KIND)
            || paths.iter().any(|path| named(&REFERENCE_FIELDS, path))
        {
            View::References
        } else if paths.iter().all(|path| named(&ENVELOPE_FIELDS, path)) {
            View::Envelopes
        } else {
            View::Records
        };
        Ok(Self { view, opened: 0, counts: References::default() })
    }

    /// `scanned` is the size of the sources so far; opened records count against the same limit.
    pub(super) fn row(
        &mut self, source: &Source, line: &[u8], filter: Option<&Predicate>, patterns: &Patterns, scanned: u64,
    ) -> Result<Row> {
        if matches!(self.view, View::References) {
            return Ok(Row::Line);
        }
        let Some((line, mut reference)) = std::str::from_utf8(line).ok().map(str::trim_ascii_end)
            .and_then(|line| Some((line, codex_rollout::parse_payload_reference(line)?)))
        else {
            return Ok(Row::Line);
        };
        let payload = reference["payload"].take();
        reference["type"] = payload["item_type"].clone();
        if filter.is_some_and(|filter| filter.decided(&reference, patterns, &ENVELOPE_FIELDS) == Some(false)) {
            return Ok(Row::Excluded);
        }
        if reference["type"] == NEVER_OPENED {
            self.counts.context_replay += 1;
            return Ok(Row::Line);
        }
        if matches!(self.view, View::Envelopes) {
            self.counts.resolved += 1;
            return Ok(Row::Record(reference.to_string()));
        }
        let bytes = payload["bytes"].as_u64().unwrap_or(0);
        if bytes > MAX_RECORD_BYTES as u64 {
            self.counts.over_8_mib += 1;
            return Ok(Row::Line);
        }
        if scanned.saturating_add(self.opened).saturating_add(bytes) > MAX_SCAN_MIB << 20 {
            return Err(OVER_SCAN_LIMIT.into());
        }
        self.opened += bytes;
        // A snapshot has no location to find the record from.
        let record = match source {
            Source::File(path) => codex_rollout::hydrate_verification_line(path, line, MAX_RECORD_BYTES).ok(),
            Source::Artifact(_) => None,
        };
        Ok(match record {
            Some(record) => {
                self.counts.resolved += 1;
                Row::Record(record)
            }
            None => {
                self.counts.unavailable += 1;
                Row::Line
            }
        })
    }
}
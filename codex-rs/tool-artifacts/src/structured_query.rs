//! Bounded analytical projections. A prefix digest is never an edit guard.
mod groups;
mod limits;
mod predicate;
mod projection;
mod record_framing;
mod references;
mod row_decode;
mod row_page;
mod top_rows;

use crate::structured::{Format, MalformedRows};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use groups::Groups;
use limits::QueryPlan;
use predicate::Predicate;
use projection::Expression;
use projection::finite_number;
use projection::project_fields;
use record_framing::RecordFraming;
use record_framing::Step;
use references::{ReferenceReader, Row};
use row_decode::decode_row;
use row_page::{Continuation, Position, RowPage, STALE, Totals};
use top_rows::TopRows;

const MIB: usize = 1 << 20;
const MAX_QUERY_ARTIFACT_BYTES: usize = 8 * MIB;
// Names `MAX_QUERY_ARTIFACT_BYTES`; the read limit takes only static text.
const QUERY_ARTIFACT_TOO_LARGE: &str = "query artifact exceeds 8 MiB";
const MAX_SCAN_MIB: u64 = 512;
type Result<T> = std::result::Result<T, String>;
type Fields = BTreeMap<String, Value>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    format: Format,
    select: BTreeMap<String, Expression>,
    filter: Option<Predicate>,
    group_by: Option<Vec<String>>,
    top_k: Option<Top>,
    /// `max_rows` is the name that the structured selector of a read uses.
    #[serde(alias = "max_rows")]
    limit: Option<usize>,
    malformed_rows: Option<MalformedRows>,
    #[serde(skip_serializing)]
    continuation: Option<Continuation>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Top {
    field: String,
    k: usize,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub enum Source {
    File(PathBuf),
    Artifact(Arc<crate::ToolOutputSnapshot>),
}
impl Source {
    fn open(&self) -> Result<(Box<dyn Read + '_>, u64)> {
        match self {
            Self::File(path) => {
                let f = std::fs::File::open(path).map_err(err)?;
                let m = f.metadata().map_err(err)?;
                if !m.is_file() {
                    return Err("regular file required".into());
                }
                Ok((Box::new(f.take(m.len())), m.len()))
            }
            Self::Artifact(a) => {
                if !a.metadata.coverage_complete()
                    || a.metadata.canonical_bytes != a.bytes.len() as u64
                    || a.authenticity() != crate::HistoricalAuthenticity::Authenticated
                {
                    return Err("incomplete or unauthenticated artifact".into());
                }
                Ok((Box::new(&a.bytes[..]), a.bytes.len() as u64))
            }
        }
    }
}

const ROW_OUTPUT_OVER_BUDGET: &str = concat!(
    "Returned rows exceed the output budget. ",
    "Use a smaller limit only to match a smaller row count specified by the original request. ",
    "Use limit:0 only when the request requires no ordinary returned rows. ",
    "For required rows, acquire the original population in bounded batches and preserve the requested rows, filters and order. Report rows that cannot be recovered.",
);
const QUERY_OUTPUT_OVER_BUDGET: &str =
    "Separate only independent outputs. For results that depend on the full population, process bounded batches only if the original filters, order, groups and top rows can be preserved across batches. Report any result that cannot be recovered.";

impl Query {
    pub const DEFAULT_ROW_LIMIT: usize = 20;
    pub const MAX_ROW_LIMIT: usize = 1000;

    /// How much of the encoded query is the cursor that the page before it returned.
    pub fn continuation_bytes(&self) -> usize {
        self.continuation.as_ref().and_then(|cursor| serde_json::to_vec(cursor).ok()).map_or(0, |bytes| bytes.len())
    }

    pub fn requested_row_limit(&self) -> Option<usize> {
        self.limit
    }

    pub fn execute(
        self,
        sources: Vec<(String, Source)>,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let QueryPlan { paths, patterns, by, limit } = self.plan()?;
        let mut references = ReferenceReader::new(&self, &paths)?;
        let paths: Vec<_> = paths.iter().map(String::as_str).collect();
        let mut groups = Groups::default();
        let mut pins = json!({});
        let prior = self.continuation.as_ref()
            .map(|c| c.validate(sources.len(), limit)).transpose()?;
        let mut totals = prior.map_or_else(Totals::default, |c| c.totals);
        let mut page = RowPage::default();
        let mut prefixes = Vec::new();
        let mut top = TopRows::default();
        let mut errors = vec![];
        let mut bytes = 0u64;
        for (source_index, (name, source)) in sources.iter().enumerate() {
            let (reader, available) = source.open()?;
            let size = prior.map_or(available, |c| c.pinned_bytes[source_index]);
            if size > available || (self.format == Format::Json && size != available) {
                return Err(STALE.into());
            }
            bytes = bytes.checked_add(size).ok_or("scan size overflow")?;
            if bytes > MAX_SCAN_MIB << 20 || !pins[name].is_null() {
                return Err(format!("duplicate source or scan over {MAX_SCAN_MIB} MiB"));
            }
            let mut framing = RecordFraming::new(name, self.format, reader, size);
            loop {
                if cancel.is_cancelled() {
                    return Err("cancelled".into());
                }
                let (begin, end, first) = match framing.step()? {
                    Step::Record { begin, end, first } => (begin, end, first),
                    Step::Continue => continue,
                    Step::End => break,
                };
                let position = Position { source_index, byte_start: begin };
                // Later pages still frame and hash the complete pinned population,
                // but only decode records needed for the requested row window.
                if prior.is_some_and(|c| position < c.next || page.full()) {
                    framing.clear_record();
                    continue;
                }
                if prior.is_none() {
                    totals.scanned += 1;
                }
                let parsed = match references.row(source, &framing.buf, self.filter.as_ref(), &patterns, bytes)? {
                    Row::Line => decode_row(&framing.buf, begin, &paths),
                    Row::Record(record) => decode_row(record.as_bytes(), begin, &paths),
                    Row::Excluded => {
                        framing.clear_record();
                        continue;
                    }
                };
                framing.clear_record();
                let locator = || json!({"source":name,"line":first,"byte_start":begin,"byte_end":end});
                let row = match parsed {
                    Ok(v) => v,
                    Err(e) => {
                        if prior.is_some() {
                            continue;
                        }
                        totals.malformed += 1;
                        match self.malformed_rows.unwrap_or(MalformedRows::Error){
                        MalformedRows::Error=>return Err(format!("{}: {e}", locator())),
                        MalformedRows::Report if errors.len()<32=>errors.push(json!({"locator":locator(),"error":e.chars().take(200).collect::<String>()})),
                        _=>{}
                    }
                        continue;
                    }
                };
                if let Some(p) = &self.filter
                    && !p.accepts(&row, &patterns)?
                {
                    continue;
                }
                let fields = project_fields(&self.select, &row, first)?;
                if prior.is_none() {
                    totals.matched += 1;
                    groups.add(by, &fields)?;
                }
                // Rows left out still had to satisfy the projection and group limits above.
                let top_k = self.top_k.as_ref().filter(|_| prior.is_none());
                if top_k.is_none() && page.is_closed(limit) {
                    continue;
                }
                let event = json!({"locator":locator(),"fields":fields});
                page.offer(position, &event, limit)?;
                if let Some(t) = top_k
                    && let Some(x) = finite_number(&event["fields"][&t.field])
                {
                    top.offer(t.k, x, event)?;
                }
            }
            if !framing.covered(size as usize) {
                return Err(format!("{name} changed during the query"));
            }
            let prefix = framing.prefix_sha256();
            pins[name] = json!({"prefix_sha256":prefix,"pinned_bytes":framing.offset,"tail_bytes":available-framing.offset as u64});
            prefixes.push((name, framing.offset as u64, prefix));
        }
        let groups = groups.finish()?;
        let population = row_page::digest(&(&self, &prefixes))?;
        let pinned_bytes = prefixes.into_iter().map(|(_, size, _)| size).collect();
        if prior.is_none() {
            totals.references = references.counts;
        }
        let Totals { matched, scanned, malformed, references } = totals;
        let evidence = json!({
            "feature":"structured_query.population",
            "source_sha256":hex::encode(Sha256::digest(concat!(
                include_str!("structured_query.rs"),
                include_str!("structured_query/groups.rs"),
                include_str!("structured_query/limits.rs"),
                include_str!("structured_query/predicate.rs"),
                include_str!("structured_query/projection.rs"),
                include_str!("structured_query/record_framing.rs"),
                include_str!("structured_query/references.rs"),
                include_str!("structured_query/row_decode.rs"),
                include_str!("structured_query/top_rows.rs"),
                include_str!("structured_query/row_page.rs"),
                include_str!("structured/rows.rs"),
            ))),
            "id":uuid::Uuid::now_v7().to_string(),
            "files":sources.len(), "bytes":bytes,
            "reduced_rows":if prior.is_none() { matched } else { 0 },
            "status":codex_protocol::artifact::FeatureStatus::ExercisedButUnverified
        });
        let mut result = json!({
            "feature_evidence":evidence,"derived":true,"pins":pins,
            "scanned":scanned,"matched":matched,"malformed":malformed,
            "errors":errors,"groups":groups,"top":top.top,
        });
        if !references.is_empty() {
            result["references"] = json!(references);
        }
        let result = page.finish(result, prior, population, pinned_bytes, totals)?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        Ok(result)
    }
}

fn query_needs_snapshot(expired: impl std::fmt::Display) -> String {
    format!("{expired} Query requires an authenticated snapshot; for command logs use read_tool_output with a structured selector.")
}

pub async fn snapshot(
    home: &std::path::Path,
    thread: &str,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Arc<crate::ToolOutputSnapshot>> {
    crate::load_tool_output_snapshot_with_limit(
        home,
        thread,
        id,
        Some(crate::SnapshotReadLimit {
            max_bytes: MAX_QUERY_ARTIFACT_BYTES,
            cancellation: cancel.clone(),
            cancelled_message: "query cancelled",
            oversized_message: QUERY_ARTIFACT_TOO_LARGE,
        }),
    )
    .await
    .map_err(|error| match error {
        crate::ReadToolOutputError::Expired => query_needs_snapshot(error.for_model()),
        _ => error.for_model(),
    })
}

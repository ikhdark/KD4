//! Bounded analytical projections. A prefix digest is never an edit guard.
mod correlation;
mod groups;
mod limits;
mod predicate;
mod projection;
mod record_framing;
mod row_decode;
mod top_rows;

use codex_protocol::artifact::script_pages::serialized_len;
use crate::structured::{Format, MalformedRows};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use correlation::PreviousEvents;
use groups::Groups;
use limits::QueryPlan;
use predicate::Predicate;
use projection::Expression;
use projection::finite_number;
use projection::project_fields;
use record_framing::RecordFraming;
use record_framing::Step;
use row_decode::RowDecoder;
use top_rows::TopRows;

const MIB: usize = 1 << 20;
const MAX_QUERY_ARTIFACT_BYTES: usize = 8 * MIB;
// Names `MAX_QUERY_ARTIFACT_BYTES`; the read limit takes only static text.
const QUERY_ARTIFACT_TOO_LARGE: &str = "query artifact exceeds 8 MiB";
const MAX_SCAN_MIB: u64 = 512;
type Result<T> = std::result::Result<T, String>;
type Fields = BTreeMap<String, Value>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    format: Format,
    select: BTreeMap<String, Expression>,
    filter: Option<Predicate>,
    correlate_by: Option<String>,
    group_by: Option<Vec<String>>,
    measures: Option<Vec<String>>,
    top_k: Option<Top>,
    limit: Option<usize>,
    malformed_rows: Option<MalformedRows>,
    after: Option<BTreeMap<String, Pin>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Top {
    field: String,
    k: usize,
}
#[derive(Deserialize)]
struct Pin {
    pinned_bytes: usize,
    prefix_sha256: String,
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
    "For required rows, acquire the original population in bounded batches and preserve the requested rows, filters, order and correlation. Report rows that cannot be recovered.",
);
const QUERY_OUTPUT_OVER_BUDGET: &str =
    "Separate only independent outputs. For results that depend on the full population, process bounded batches only if the original filters, order, groups, top rows and correlation can be preserved across batches. Report any result that cannot be recovered.";

impl Query {
    pub const DEFAULT_ROW_LIMIT: usize = 20;
    pub const MAX_ROW_LIMIT: usize = 1000;

    pub fn requested_row_limit(&self) -> Option<usize> {
        self.limit
    }

    pub fn execute(
        mut self,
        sources: Vec<(String, Source)>,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut after = self.after.take().unwrap_or_default();
        let QueryPlan { paths, patterns, by, measures, limit } = self.plan()?;
        let paths: Vec<_> = paths.iter().map(String::as_str).collect();
        let mut groups = Groups::default();
        let mut pins = json!({});
        let mut rows = vec![];
        let mut top = TopRows::default();
        let mut malformed = 0;
        let mut errors = vec![];
        let mut matched = 0;
        let mut scanned = 0;
        let mut pairs = 0;
        let mut bytes = 0u64;
        let mut retained = 0;
        for (name, source) in &sources {
            let (reader, size) = source.open()?;
            bytes = bytes.checked_add(size).ok_or("scan size overflow")?;
            if bytes > MAX_SCAN_MIB << 20 || !pins[name].is_null() {
                return Err(format!("duplicate source or scan over {MAX_SCAN_MIB} MiB"));
            }
            let mut framing = RecordFraming::new(name, self.format, reader, size);
            let prior = after.remove(name);
            let start = prior.as_ref().map_or(0, |p| p.pinned_bytes);
            let mut verified = prior.is_none();
            let mut decoder = RowDecoder::new(self.format, &paths);
            let mut previous_events = PreviousEvents::default();
            loop {
                if cancel.is_cancelled() {
                    return Err("cancelled".into());
                }
                if !verified && framing.offset == start {
                    if framing.prefix_sha256() != prior.as_ref().unwrap().prefix_sha256
                    {
                        return Err(format!("{name} prefix changed"));
                    }
                    verified = true;
                }
                let (begin, end, first) = match framing.step()? {
                    Step::Record { begin, end, first } => (begin, end, first),
                    Step::Continue => continue,
                    Step::End => break,
                };
                // Re-hash the prior prefix, but don't deserialize the old
                // records. Delimited projections still need their header.
                if begin < start && decoder.can_skip() {
                    framing.clear_record();
                    continue;
                }
                let parsed = decoder.decode(&framing.buf, begin)?;
                framing.clear_record();
                let Some(parsed) = parsed else {
                    continue;
                };
                if !verified {
                    return Err("cursor not on record boundary".into());
                }
                scanned += 1;
                let loc = json!({"source":name,"line":first,"byte_start":begin,"byte_end":end});
                let row = match parsed {
                    Ok(v) => v,
                    Err(e) => {
                        malformed += 1;
                        match self.malformed_rows.unwrap_or(MalformedRows::Error){
                        MalformedRows::Error=>return Err(format!("{loc}: {e}")),
                        MalformedRows::Report if errors.len()<32=>errors.push(json!({"locator":loc,"error":e.chars().take(200).collect::<String>()})),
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
                matched += 1;
                groups.add(by, measures, &fields)?;
                let mut event = json!({"locator":loc,"fields":fields});
                if let Some(p) = &self.correlate_by
                    && previous_events.link(p, &row, fields.len(), &mut event)?
                {
                    pairs += 1;
                }
                if rows.len() < limit {
                    retained += serialized_len(&event).map_err(|err| err.to_string())?;
                    if retained > MIB {
                        return Err(ROW_OUTPUT_OVER_BUDGET.into());
                    }
                    rows.push(event.clone());
                }
                if let Some(t) = &self.top_k
                    && let Some(x) = finite_number(&fields[&t.field])
                {
                    top.offer(t.k, x, event)?;
                }
            }
            if !verified || !framing.covered(size as usize) {
                return Err("invalid or stale prefix".into());
            }
            pins[name] = json!({"prefix_sha256":framing.prefix_sha256(),"pinned_bytes":framing.offset,"tail_bytes":size as usize-framing.offset,"from":start});
        }
        if !after.is_empty() {
            return Err("unknown cursor source".into());
        }
        let stats = groups.finish()?;
        let evidence = json!({
            "feature":"structured_query.population",
            "source_sha256":hex::encode(Sha256::digest(concat!(
                include_str!("structured_query.rs"),
                include_str!("structured_query/correlation.rs"),
                include_str!("structured_query/groups.rs"),
                include_str!("structured_query/limits.rs"),
                include_str!("structured_query/predicate.rs"),
                include_str!("structured_query/projection.rs"),
                include_str!("structured_query/record_framing.rs"),
                include_str!("structured_query/row_decode.rs"),
                include_str!("structured_query/top_rows.rs"),
                include_str!("structured/rows.rs"),
            ))),
            "id":uuid::Uuid::now_v7().to_string(),
            "files":sources.len(), "bytes":bytes, "reduced_rows":matched,
            "status":codex_protocol::artifact::FeatureStatus::ExercisedButUnverified
        });
        let result = json!({"feature_evidence":evidence,"derived":true,"pins":pins,"scanned":scanned,"matched":matched,"pairs":pairs,"malformed":malformed,"errors":errors,"rows_omitted":matched-rows.len(),"rows":rows,"groups":stats,"top":top.top});
        if serialized_len(&result).map_err(|err| err.to_string())? > MIB {
            return Err(format!("result over {} MiB. {QUERY_OUTPUT_OVER_BUDGET}", MIB >> 20));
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

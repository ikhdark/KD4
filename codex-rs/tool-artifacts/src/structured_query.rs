//! Bounded analytical projections. A prefix digest is never an edit guard.
use codex_protocol::artifact::script_pages::serialized_len;
use crate::structured::{Filter, Format, MalformedRows};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const MIB: usize = 1 << 20;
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

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Expression {
    Pointer(String),
    Derived {
        op: Scalar,
        pointer: String,
        other: Option<String>,
        n: Option<usize>,
    },
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scalar {
    ByteLen,
    CharLen,
    LineCount,
    Sha256,
    Prefix,
    NumSub,
    Coalesce,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Predicate {
    All { all: Vec<Self> },
    Any { any: Vec<Self> },
    Not { not: Box<Self> },
    Regex { pointer: String, regex: String },
    In { pointer: String, r#in: Vec<Value> },
    Leaf(Filter),
    Equality {
        #[serde(deserialize_with = "equality_filter")]
        eq: Filter,
    },
}

fn equality_filter<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Filter, D::Error> {
    let (pointer, value) = <(String, Value)>::deserialize(deserializer)?;
    Ok(Filter {
        pointer,
        op: crate::structured::Operator::Eq,
        value: Some(value),
    })
}

type Patterns = BTreeMap<String, regex::Regex>;
impl Predicate {
    fn prepare(&self, paths: &mut BTreeSet<String>, patterns: &mut Patterns) -> Result<()> {
        match self {
            Self::All { all: items } | Self::Any { any: items } => {
                for p in items {
                    p.prepare(paths, patterns)?;
                }
            }
            Self::Not { not } => not.prepare(paths, patterns)?,
            Self::Regex { pointer, regex } => {
                if regex.len() > 1024 || patterns.len() >= 8 {
                    return Err("Use at most eight regex filters of at most 1024 bytes each, or use an exact in filter".into());
                }
                patterns.insert(
                    regex.clone(),
                    regex::RegexBuilder::new(regex)
                        .size_limit(MIB)
                        .dfa_size_limit(MIB)
                        .build()
                        .map_err(|error| format!("Invalid Rust regex (1 MiB compile limit, no lookaround or backreferences): {error}. Simplify or use an exact in filter."))?,
                );
                paths.insert(pointer.clone());
            }
            Self::In { pointer, .. } => {
                paths.insert(pointer.clone());
            }
            Self::Leaf(f) | Self::Equality { eq: f } => {
                if !f.has_valid_operand() {
                    return Err("invalid filter operand".into());
                }
                paths.insert(f.pointer.clone());
            }
        }
        Ok(())
    }
    fn accepts(&self, row: &Value, patterns: &Patterns) -> Result<bool> {
        match self {
            Self::All { all } => {
                for p in all {
                    if !p.accepts(row, patterns)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Self::Any { any } => {
                for p in any {
                    if p.accepts(row, patterns)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Self::Not { not } => Ok(!not.accepts(row, patterns)?),
            Self::Regex { pointer, regex } => {
                let Some(s) = row.pointer(pointer).and_then(Value::as_str) else {
                    return Ok(false);
                };
                if s.len() > crate::ARTIFACT_REGEX_MAX_SEARCH_BYTES {
                    return Err(format!("Regex field exceeds {} bytes; choose a smaller field or an exact in filter", crate::ARTIFACT_REGEX_MAX_SEARCH_BYTES));
                }
                Ok(patterns[regex].is_match(s))
            }
            Self::In { pointer, r#in } => {
                Ok(row.pointer(pointer).is_some_and(|v| r#in.contains(v)))
            }
            Self::Leaf(f) | Self::Equality { eq: f } => crate::structured::matches(row, f),
        }
    }
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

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
fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok()).filter(|x| x.is_finite())
}

fn project(expr: &Expression, row: &Value) -> Result<Value> {
    let get = |p: &str| row.pointer(p).unwrap_or(&Value::Null);
    let Expression::Derived {
        op,
        pointer,
        other,
        n,
    } = expr
    else {
        let Expression::Pointer(p) = expr else {
            unreachable!()
        };
        return Ok(get(p).clone());
    };
    let v = get(pointer);
    let s = v.as_str();
    let b = other.as_deref().map(get);
    Ok(match op {
        Scalar::ByteLen => json!(s.map(str::len)),
        Scalar::CharLen => json!(s.map(|s| s.chars().count())),
        Scalar::LineCount => json!(s.map(|s| s.lines().count())),
        Scalar::Sha256 => json!(s.map(|s| hex::encode(Sha256::digest(s)))),
        Scalar::Prefix => json!(s.map(|s| s.chars().take(n.unwrap_or(160)).collect::<String>())),
        Scalar::NumSub => json!(
            finite_number(v)
                .zip(b.and_then(finite_number))
                .map(|(a, b)| a - b)
                .filter(|x| x.is_finite())
        ),
        Scalar::Coalesce => {
            if v.is_null() {
                b.cloned().unwrap_or_default()
            } else {
                v.clone()
            }
        }
    })
}
#[derive(Default)]
struct Group {
    count: usize,
    samples: BTreeMap<String, Vec<f64>>,
}
impl Group {
    fn finish(self, key: String) -> Result<Value> {
        let mut stats = json!({});
        for (name, mut a) in self.samples {
            a.sort_unstable_by(f64::total_cmp);
            let n = a.len();
            let sum = a.iter().sum::<f64>();
            if !sum.is_finite() {
                return Err("sum overflow".into());
            }
            let q = |p: usize| a.get((n * p).div_ceil(100).checked_sub(1)?);
            stats[name] = json!({"numeric":n,"missing_or_nonnumeric":self.count-n,"sum":(n>0).then_some(sum),
                "min":a.first(),"max":a.last(),"p50":q(50),"p90":q(90),"p99":q(99)});
        }
        Ok(
            json!({"key":serde_json::from_str::<Value>(&key).map_err(err)?,"count":self.count,"stats":stats}),
        )
    }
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

impl Query {
    pub const DEFAULT_ROW_LIMIT: usize = 20;
    pub const MAX_ROW_LIMIT: usize = 1000;
    const MAX_SCALAR_BYTES: usize = 8192;

    pub fn requested_row_limit(&self) -> Option<usize> {
        self.limit
    }

    pub fn execute(
        self,
        sources: Vec<(String, Source)>,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let mut paths = BTreeSet::new();
        let mut patterns = Patterns::new();
        if let Some(p) = &self.filter {
            p.prepare(&mut paths, &mut patterns)?;
        }
        for expr in self.select.values() {
            match expr {
                Expression::Pointer(p) => {
                    paths.insert(p.clone());
                }
                Expression::Derived {
                    op,
                    pointer,
                    other,
                    n,
                } => {
                    if matches!(op, Scalar::NumSub | Scalar::Coalesce) != other.is_some() {
                        return Err("Only num_sub and coalesce require an other pointer; omit it for other projections".into());
                    }
                    if n.is_some_and(|n| n > 8192) {
                        return Err("prefix n must be at most 8192 characters".into());
                    }
                    paths.insert(pointer.clone());
                    paths.extend(other.clone());
                }
            }
        }
        paths.extend(self.correlate_by.clone());
        let paths: Vec<_> = paths.iter().map(String::as_str).collect();
        let by = self.group_by.unwrap_or_default();
        let measures = self.measures.unwrap_or_default();
        let limit = self.limit.unwrap_or(Self::DEFAULT_ROW_LIMIT);
        if paths
            .iter()
            .any(|p| !crate::structured::valid_pointer(p) || p.matches('/').count() > 32)
        {
            return Err("Use RFC 6901 pointers up to 32 levels deep; escape ~ as ~0 and / as ~1 in keys".into());
        }
        if self.select.len() > 32 || paths.len() > 96 {
            return Err("Use at most 32 select aliases and 96 distinct query pointers".into());
        }
        if limit > Self::MAX_ROW_LIMIT {
            return Err(format!("limit must be 0..={}; filter rows or use group_by for counts", Self::MAX_ROW_LIMIT));
        }
        if self.top_k.as_ref().is_some_and(|t| t.k == 0 || t.k > 100) {
            return Err("top_k.k must be 1..=100".into());
        }
        if by.iter()
            .chain(&measures)
            .chain(self.top_k.iter().map(|t| &t.field))
            .any(|s| !self.select.contains_key(s))
        {
            return Err("group_by, measures and top_k.field must name select aliases, not pointers".into());
        }
        if measures.iter().collect::<BTreeSet<_>>().len() != measures.len() {
            return Err("measures must contain distinct select aliases".into());
        }
        let mut groups = BTreeMap::<String, Group>::new();
        let mut pins = json!({});
        let mut rows = vec![];
        let mut top = Vec::<(f64, Value)>::new();
        let mut malformed = 0;
        let mut errors = vec![];
        let mut matched = 0;
        let mut scanned = 0;
        let mut pairs = 0;
        let mut samples = 0;
        let mut bytes = 0u64;
        let mut retained = 0;
        let mut top_sizes = Vec::<usize>::new();
        let mut top_bytes = 0usize;
        let mut after = self.after.unwrap_or_default();
        for (name, source) in &sources {
            let (reader, size) = source.open()?;
            bytes = bytes.checked_add(size).ok_or("scan size overflow")?;
            if bytes > 512 << 20 || !pins[name].is_null() {
                return Err("duplicate source or scan over 512 MiB".into());
            }
            let mut reader = BufReader::new(reader.take(size));
            let mut hash = Sha256::new();
            let mut offset = 0usize;
            let mut line = 1;
            let prior = after.remove(name);
            let start = prior.as_ref().map_or(0, |p| p.pinned_bytes);
            let mut verified = prior.is_none();
            let mut headers = None;
            let mut lag = BTreeMap::<String, (Value, usize)>::new();
            let mut lag_bytes = 0;
            let mut array = false;
            let mut done = false;
            let mut comma = false;
            let mut quoted = false;
            let mut escape = false;
            let mut depth = 0i32;
            let mut buf = Vec::new();
            let mut record_line = 1;
            let mut record_start = 0;
            loop {
                if cancel.is_cancelled() {
                    return Err("cancelled".into());
                }
                if !verified && offset == start {
                    if hex::encode(hash.clone().finalize()) != prior.as_ref().unwrap().prefix_sha256
                    {
                        return Err(format!("{name} prefix changed"));
                    }
                    verified = true;
                }
                let old = buf.len();
                let mut delimiter = b'\n';
                if self.format == Format::Json {
                    delimiter = 0;
                    loop {
                        let chunk = reader.fill_buf().map_err(err)?;
                        if chunk.is_empty() {
                            break;
                        }
                        let mut used = 0;
                        for &b in chunk {
                            used += 1;
                            if quoted {
                                if escape {
                                    escape = false
                                } else if b == b'\\' {
                                    escape = true
                                } else if b == b'"' {
                                    quoted = false
                                }
                            } else if done && !b.is_ascii_whitespace() {
                                return Err("trailing JSON".into());
                            } else if !array
                                && depth == 0
                                && b == b'['
                                && buf.iter().all(u8::is_ascii_whitespace)
                            {
                                array = true;
                                delimiter = b;
                                break;
                            } else if array && depth == 0 && matches!(b, b',' | b']') {
                                delimiter = b;
                                break;
                            } else {
                                match b {
                                    b'"' => quoted = true,
                                    b'[' | b'{' => depth += 1,
                                    b']' | b'}' => depth -= 1,
                                    _ => {}
                                }
                            }
                            buf.push(b);
                        }
                        reader.consume(used);
                        if buf.len() > 8 * MIB {
                            return Err("JSON row over 8 MiB".into());
                        }
                        if delimiter != 0 {
                            break;
                        }
                    }
                } else {
                    reader
                        .by_ref()
                        .take((8 * MIB + 1 + usize::from(self.format == Format::Jsonl) - buf.len()) as u64)
                        .read_until(b'\n', &mut buf)
                        .map_err(err)?;
                }
                // JSONL charges the record, not LF/CRLF. Keep framing in
                // buf for the original digest, offsets and tail handling.
                let mut row_bytes = buf.len();
                if self.format == Format::Jsonl && buf.ends_with(b"\n") {
                    row_bytes -= if buf.ends_with(b"\r\n") { 2 } else { 1 };
                }
                if row_bytes > 8 * MIB {
                    return Err(format!("{name}:{record_line} row over 8 MiB"));
                }
                if self.format != Format::Json {
                    if old == buf.len() || buf.last() != Some(&b'\n') {
                        break;
                    }
                    if matches!(self.format, Format::Csv | Format::Tsv) {
                        for b in &buf[old..] {
                            if *b == b'"' {
                                quoted = !quoted
                            }
                        }
                        if quoted {
                            continue;
                        }
                    }
                } else if delimiter == 0 && array && !done {
                    return Err("unterminated JSON array".into());
                }
                hash.update(&buf);
                let end = offset + buf.len();
                offset = end;
                let first = record_line;
                let begin = record_start;
                line += buf.iter().filter(|&&b| b == b'\n').count();
                if self.format == Format::Json && delimiter != 0 {
                    hash.update([delimiter]);
                    offset += 1;
                }
                record_line = line;
                record_start = offset;
                if self.format == Format::Json {
                    // A final whitespace run after ']' is part of the pin.
                    // Revisit the boundary check once after hashing it.
                    if done && buf.is_empty() {
                        break;
                    }
                    if done || delimiter == b'[' {
                        buf.clear();
                        continue;
                    }
                    done = delimiter == b']' || delimiter == 0;
                    if done && array && !comma && buf.iter().all(u8::is_ascii_whitespace) {
                        buf.clear();
                        continue;
                    }
                    comma = delimiter == b',';
                }
                // Re-hash the prior prefix, but don't deserialize the old
                // records. Delimited projections still need their header.
                if begin < start
                    && (headers.is_some() || matches!(self.format, Format::Json | Format::Jsonl))
                {
                    buf.clear();
                    continue;
                }
                let raw = if begin == 0 {
                    buf.strip_prefix(&[239, 187, 191]).unwrap_or(&buf)
                } else {
                    &buf
                };
                let parsed = match self.format {
                    Format::Json | Format::Jsonl => serde_json::from_slice::<&RawValue>(raw)
                        .map_err(err)
                        .and_then(|r| prune(r, &paths)),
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
                        if let Some(h) = &headers {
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
                            headers = Some(h);
                            buf.clear();
                            continue;
                        }
                    }
                };
                buf.clear();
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
                let mut fields = Fields::new();
                for (alias, expr) in &self.select {
                    let v = project(expr, &row)?;
                    if v.is_object() || v.is_array() {
                        return Err(format!(
                            "select alias {alias} at line {first} returned a container; point to a scalar field or array element"
                        ));
                    }
                    if let Some(s) = v.as_str()
                        && s.len() > Self::MAX_SCALAR_BYTES
                    {
                        return Err(format!(
                            "select alias {alias} at line {first} returned {} UTF-8 bytes (maximum {}); use {{op:'prefix',pointer,n:160}} for a preview or {{op:'byte_len',pointer}} for the size",
                            s.len(), Self::MAX_SCALAR_BYTES
                        ));
                    }
                    fields.insert(alias.clone(), v);
                }
                matched += 1;
                let key = json!(by.iter().map(|k| &fields[k]).collect::<Vec<_>>()).to_string();
                if key.len() > 1024 || groups.len() >= 1024 && !groups.contains_key(&key) {
                    return Err("group budget exceeded".into());
                }
                let group = groups.entry(key).or_default();
                group.count += 1;
                for alias in &measures {
                    let v = group.samples.entry(alias.clone()).or_default();
                    if let Some(x) = finite_number(&fields[alias])
                    {
                        samples += 1;
                        if samples > 1_000_000 {
                            return Err("quantile sample limit".into());
                        }
                        v.push(x);
                    }
                }
                let mut event = json!({"locator":loc,"fields":fields});
                if let Some(p) = &self.correlate_by
                    && let Some(id) = row
                        .pointer(p)
                        .filter(|id| !id.is_null() && !id.is_array() && !id.is_object())
                {
                    let k = id.to_string();
                    let cost = k.len() + serialized_len(&event).map_err(|err| err.to_string())? + 512 + fields.len() * 128;
                    let previous = lag.remove(&k);
                    lag_bytes += cost;
                    if let Some((_, n)) = &previous {
                        lag_bytes -= n
                    }
                    if lag_bytes > 16 * MIB {
                        return Err("correlation budget exceeded".into());
                    }
                    lag.insert(k, (event.clone(), cost));
                    if let Some((prev, _)) = previous {
                        pairs += 1;
                        event["previous"] = prev
                    }
                }
                if rows.len() < limit {
                    retained += serialized_len(&event).map_err(|err| err.to_string())?;
                    if retained > MIB {
                        return Err("reduce limit or projection".into());
                    }
                    rows.push(event.clone());
                }
                if let Some(t) = &self.top_k
                    && let Some(x) = finite_number(&fields[&t.field])
                {
                    let i = top.partition_point(|(score, _)| *score >= x);
                    if i < t.k {
                        top_sizes.insert(i, serialized_len(&event).map_err(|err| err.to_string())?);
                        top_bytes += top_sizes[i];
                        if top_sizes.len() > t.k {
                            top_bytes -= top_sizes.pop().unwrap_or_default();
                        }
                        if top_bytes > MIB {
                            return Err("top projections over 1 MiB".into());
                        }
                        top.insert(i, (x, event));
                        top.truncate(t.k)
                    }
                }
            }
            if !verified
                || reader.get_ref().limit() != 0
                || offset > size as usize
                || (self.format == Format::Json && offset != size as usize)
            {
                return Err("invalid or stale prefix".into());
            }
            pins[name] = json!({"prefix_sha256":hex::encode(hash.finalize()),"pinned_bytes":offset,"tail_bytes":size as usize-offset,"from":start});
        }
        if !after.is_empty() {
            return Err("unknown cursor source".into());
        }
        let stats = groups
            .into_iter()
            .map(|(k, g)| g.finish(k))
            .collect::<Result<Vec<_>>>()?;
        let evidence = json!({
            "feature":"structured_query.population",
            "source_sha256":hex::encode(Sha256::digest(include_bytes!("structured_query.rs"))),
            "id":uuid::Uuid::now_v7().to_string(),
            "files":sources.len(), "bytes":bytes, "reduced_rows":matched,
            "status":codex_protocol::artifact::FeatureStatus::ExercisedButUnverified
        });
        let result = json!({"feature_evidence":evidence,"derived":true,"pins":pins,"scanned":scanned,"matched":matched,"pairs":pairs,"malformed":malformed,"errors":errors,"rows_omitted":matched-rows.len(),"rows":rows,"groups":stats,"top":top});
        if serialized_len(&result).map_err(|err| err.to_string())? > MIB {
            return Err("result over 1 MiB; narrow projection/groups".into());
        }
        Ok(result)
    }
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
            max_bytes: 8 * MIB,
            cancellation: cancel.clone(),
            cancelled_message: "query cancelled",
            oversized_message: "query artifact exceeds 8 MiB",
        }),
    )
    .await
    .map_err(|error| match error {
        crate::ReadToolOutputError::Expired => format!(
            "{} Query requires an authenticated snapshot; for command logs use read_tool_output with a structured selector.",
            error.for_model()
        ),
        _ => error.for_model(),
    })
}

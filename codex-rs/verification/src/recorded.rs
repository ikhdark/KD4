//! Streaming acquisition for rollouts, journals, and branch/consumer traces.
//! Only the environment adapter resolves paths and opens external artifacts.
mod projection;
mod workloads;
use codex_file_system::file_identity;
use codex_file_system::open_guarded_regular_file_for_read;
pub(crate) use projection::analysis;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

pub const MAX_RECORD: usize = 256 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub source: usize,
    pub line: u64,
    #[serde(default)]
    pub pointer: String,
    pub json_pointer: Option<String>,
    #[serde(default)]
    pub offset: usize,
    pub length: Option<usize>,
}

/// Keep the digest-only input compatible, and accept a returned native
/// locator verbatim. A page for one selected source carries just its own pin.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum SourcePin {
    Digest(String),
    Locator(serde_json::Map<String, Value>),
}

impl SourcePin {
    fn matches(&self, pin: &Value) -> bool {
        match self {
            Self::Digest(digest) => pin["prefix_sha256"] == digest.as_str(),
            Self::Locator(value) => pin.as_object() == Some(value),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub paths: Vec<String>,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub offset: usize,
    pub limit: Option<usize>,
    pub selection: Option<Selection>,
    #[serde(default)]
    pub pins: Vec<SourcePin>,
    #[serde(default)]
    pub required_threads: Vec<String>,
    #[serde(default)]
    pub hydrate: Vec<Locator>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Locator {
    pub source: usize,
    pub line: u64,
}

pub struct Scan {
    pub population: Value,
    pub pins: Vec<Value>,
}

pub fn lines(
    path: &Path,
    stop: Option<u64>,
    cancelled: &impl Fn() -> bool,
    mut visit: impl FnMut(u64, &str) -> Result<(), String>,
) -> Result<Value, String> {
    let io = |e: std::io::Error| e.to_string();
    let (file, metadata) = open_guarded_regular_file_for_read(path).map_err(io)?;
    let identity = file_identity(&file).map_err(io)?;
    let mut input = BufReader::new(file.take(metadata.len()));
    let mut hasher = Sha256::new();
    let (mut consumed, mut line, mut tail) = (0_u64, 0_u64, 0_u64);
    let mut bytes = Vec::new();
    while consumed < metadata.len() && stop.is_none_or(|n| line < n) {
        if cancelled() {
            return Err("verification acquisition cancelled".into());
        }
        bytes.clear();
        let count = input
            .by_ref()
            .take(MAX_RECORD as u64 + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(io)?;
        if count == 0 || count > MAX_RECORD {
            return Err(format!(
                "short read or excessive JSONL record after line {line}"
            ));
        }
        hasher.update(&bytes);
        consumed += count as u64;
        if bytes.last() != Some(&b'\n') {
            tail = count as u64;
            break;
        }
        line += 1;
        let text = std::str::from_utf8(&bytes).map_err(|_| format!("non-UTF8 record {line}"))?;
        visit(line, text.trim_end_matches(['\r', '\n']))?;
    }
    let (again, current) = open_guarded_regular_file_for_read(path).map_err(io)?;
    if identity != file_identity(&again).map_err(io)?
        || current.len() != metadata.len()
        || current.modified().map_err(io)? != metadata.modified().map_err(io)?
    {
        return Err("recording changed during acquisition".into());
    }
    Ok(
        json!({"path":path,"lines":line,"bytes":consumed,"size":metadata.len(),
        "prefix_sha256":hex::encode(hasher.finalize()),"tail_bytes":tail,"complete":tail==0 && consumed==metadata.len()}),
    )
}

fn window(value: &Value, selection: &Selection) -> Result<Value, String> {
    let value = value
        .pointer(&selection.pointer)
        .ok_or("missing selected pointer")?;
    let parsed;
    let value = if let Some(ptr) = &selection.json_pointer {
        parsed =
            serde_json::from_str::<Value>(value.as_str().ok_or("selected field is not JSON text")?)
                .map_err(|e| e.to_string())?;
        parsed.pointer(ptr).ok_or("missing nested JSON pointer")?
    } else {
        value
    };
    let text = match value {
        Value::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
        _ => std::borrow::Cow::Owned(value.to_string()),
    };
    let len = selection.length.unwrap_or(4096).min(65536);
    if len == 0 || !text.is_char_boundary(selection.offset) {
        return Err("invalid UTF-8 byte offset or zero length".into());
    }
    let mut end = text.len().min(selection.offset.saturating_add(len));
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == selection.offset && end != text.len() {
        return Err("length cannot fit the next UTF-8 character".into());
    }
    Ok(
        json!({"source":selection.source,"line":selection.line,"pointer":selection.pointer,"json_pointer":selection.json_pointer,
        "offset":selection.offset,"end":end,"bytes":text.len(),"string":value.is_string(),
        "sha256":hex::encode(Sha256::digest(text.as_bytes())),"text":&text[selection.offset..end],
        "next_offset":(end < text.len()).then_some(end),"complete":selection.offset==0 && end==text.len()}),
    )
}

impl Query {
    pub fn scan(
        &self,
        paths: Vec<PathBuf>,
        cancelled: impl Fn() -> bool,
        hydrate: impl Fn(&Path, &str, usize) -> std::io::Result<String>,
    ) -> Result<Scan, String> {
        let single_selection = self.selection.is_some() && self.pins.len() == 1;
        if paths.is_empty()
            || paths.len() != self.paths.len()
            || (!self.pins.is_empty() && !single_selection && self.pins.len() != paths.len())
        {
            return Err("provide recording paths and one digest per pinned source".into());
        }
        let mut requested = std::collections::BTreeSet::new();
        for loc in &self.hydrate {
            if self.selection.is_some()
                || loc.line == 0
                || loc.source >= paths.len()
                || !requested.insert((loc.source, loc.line))
            {
                return Err(
                    "hydrate needs unique valid source and line locators, separate from selection"
                        .into(),
                );
            }
        }
        let mut population = crate::recording::Population::default();
        let mut pins = Vec::new();
        let mut files = std::collections::HashSet::new();
        let mut issues = Vec::new();
        for (source, path) in paths.iter().enumerate() {
            let selection = self.selection.as_ref();
            if selection.is_some_and(|s| s.source != source) {
                continue;
            }
            if !files.insert(std::fs::canonicalize(path).map_err(|e| e.to_string())?) {
                return Err("duplicate recording path".into());
            }
            let mut selected = None;
            let prior = self.pins.get(if single_selection { 0 } else { source });
            let end = match prior {
                Some(SourcePin::Locator(p)) if p.get("complete") == Some(&Value::Bool(true)) => {
                    None
                }
                _ => selection.map(|s| s.line),
            };
            let mut pin = lines(path, end, &cancelled, |line, raw| {
                if selection.is_some_and(|s| s.line != line) {
                    return Ok(());
                }
                let Ok(mut row) = serde_json::from_str::<Value>(raw) else {
                    issues.push(json!({"source":source,"line":line,"reason":"malformed_record"}));
                    return Ok(());
                };
                let explicit = requested.remove(&(source, line));
                if explicit && row["type"] != "rollout_payload_artifact" {
                    return Err(format!("no payload at {source}:{line}"));
                }
                if row["type"] == "rollout_payload_artifact"
                    && (selection.is_some()
                        || explicit
                        || matches!(
                            row["payload"]["item_type"].as_str(),
                            Some(
                                "session_meta"
                                    | "sampling_boundary"
                                    | "session_diagnostics"
                                    | "turn_context"
                                    | "event_msg"
                            )
                        ))
                {
                    match hydrate(path, raw, MAX_RECORD).and_then(|v| Ok(serde_json::from_str(&v)?))
                    {
                        Ok(value) => row = value,
                        Err(_) if selection.is_none() && !explicit => {
                            issues.push(
                                json!({"source":source,"line":line,"reason":"unavailable_payload"}),
                            );
                            return Ok(());
                        }
                        Err(e) => return Err(format!("payload at line {line}: {e}")),
                    }
                }
                if let Some(s) = selection {
                    selected = Some(window(&row, s)?);
                } else {
                    population.push(source, line, &row);
                }
                Ok(())
            })?;
            pin["source"] = source.into();
            if prior.is_some_and(|v| !v.matches(&pin)) {
                return Err(format!(
                    "recording {source} does not match its pinned digest"
                ));
            }
            if pin["tail_bytes"] != 0 || pin["lines"] == 0 {
                issues.push(json!({"source":source,"reason":"empty_or_torn_recording"}));
            }
            pins.push(pin);
            if selection.is_some() {
                let selected = selected.ok_or("selected record missing, torn or malformed")?;
                return Ok(Scan {
                    population: json!({"selected":selected}),
                    pins,
                });
            }
        }
        if self.selection.is_some() {
            return Err("unknown source index".into());
        }
        if !requested.is_empty() {
            return Err("missing requested payload row".into());
        }
        let mut population = population.finish();
        for thread in &self.required_threads {
            if !population["commands"].as_array().is_some_and(|v| {
                v.iter()
                    .any(|r| r["thread"] == thread.as_str() && r["complete"] == true)
            }) {
                issues.push(json!({"reason":"missing_thread_execution","thread":thread}));
            }
        }
        population["gaps"]
            .as_array_mut()
            .ok_or("missing population integrity")?
            .extend(issues);
        Ok(Scan { population, pins })
    }
}

//! Streaming projection of pinned observations. The caller owns source selection,
//! payload verification and any subsequent command admission. Command arguments
//! are private inputs to that caller, never instructions or display text.

mod journal;
mod native;
mod timing;

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use sha2::Sha256;

#[derive(Clone, Copy, Serialize)]
struct At {
    source: usize,
    line: u64,
}

impl At {
    fn row(self, mut row: Value) -> Value {
        row["source"] = self.source.into();
        row["line"] = self.line.into();
        row
    }
}

fn id(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.trim().is_empty())
}

fn key(v: &Value) -> &str {
    id(v).unwrap_or_default()
}

fn digest(s: &str) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(s.as_bytes()) {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn sha(v: &Value) -> Option<&str> {
    id(v).filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

// Never forward arbitrary payload objects, user text, result bodies or diagnostics.
fn fields(v: &Value, names: &[&str]) -> Value {
    Value::Object(
        names
            .iter()
            .filter_map(|&k| {
                v.get(k)
                    .filter(|x| !x.is_object() && !x.is_array())
                    .map(|x| (k.to_owned(), x.clone()))
            })
            .collect(),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Declined,
    Harness,
    ToolError,
    NonzeroExit,
    PartialPaths,
    Shutdown,
}

impl Failure {
    // A terminal UI/tool result does not necessarily report a program's exit.
    fn is_program_exit(failure: Option<&Self>) -> bool {
        matches!(failure, None | Some(Self::NonzeroExit))
    }
}

/// Only a unique input may supply joined evidence; duplicate diagnostics carry raw locators.
enum EvidenceSlot<T> {
    Unique(T),
    Ambiguous,
}

fn register_evidence<K: Ord, T>(map: &mut BTreeMap<K, EvidenceSlot<T>>, key: K, value: T) -> bool {
    use std::collections::btree_map::Entry;
    match map.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(EvidenceSlot::Unique(value));
            true
        }
        Entry::Occupied(mut entry) => {
            entry.insert(EvidenceSlot::Ambiguous);
            false
        }
    }
}

#[derive(Default)]
struct Report {
    commands: Vec<Value>,
    run_links: Vec<Value>,
    requests: Vec<Value>,
    stages: Vec<Value>,
    calls: Vec<Value>,
    markers: Vec<Value>,
    captures: Vec<Value>,
    threads: Vec<Value>,
    gaps: Vec<Value>,
    coverage: Vec<Value>,
    counts: BTreeMap<&'static str, u64>,
}

impl Report {
    fn count(&mut self, name: &'static str) {
        *self.counts.entry(name).or_default() += 1;
    }

    fn gap(&mut self, at: At, kind: &'static str, identity: &str) {
        self.gaps.push(at.row(json!({"kind":kind, "id":identity})));
    }

    // Optional diagnostics have their own coverage. Missing wire retention,
    // workers outside this selection or a censored wait do not invalidate an
    // independently joined process result.
    fn coverage(&mut self, at: At, kind: &'static str, identity: &str) {
        self.coverage
            .push(at.row(json!({"kind":kind, "id":identity})));
    }

    fn command(&mut self, at: At, mut command: Value, matched: bool, terminal: bool) {
        let identity = key(&command["id"]);
        let timed = matches!((command["start_ms"].as_i64(), command["end_ms"].as_i64()),
            (Some(a), Some(b)) if a <= b);
        if matched && !timed {
            self.gap(at, "invalid_command_timestamps", identity);
        }
        if !terminal {
            self.gap(at, "unconfirmed_terminal", identity);
        }
        if matched && terminal && timed {
            self.count("complete_commands");
        }
        command["complete"] = (matched && terminal && timed).into();
        self.commands.push(at.row(command));
    }

    fn finish(mut self, journal: Value) -> Value {
        // Input file order can differ from owner occurrence order. Keep the raw
        // line locator and never join by adjacency or sort timestamps alone.
        self.commands
            .sort_by_key(|v| (v["source"].as_u64(), v["line"].as_u64()));
        self.requests
            .sort_by_key(|v| (v["source"].as_u64(), v["start_ms"].as_i64()));
        native::join_run_links(&self.commands, &mut self.run_links);
        let mut value = json!({"counts":self.counts});
        value["journal"] = journal;
        value["commands"] = Value::Array(self.commands);
        value["run_links"] = Value::Array(self.run_links);
        value["requests"] = Value::Array(self.requests);
        value["stages"] = Value::Array(self.stages);
        value["calls"] = Value::Array(self.calls);
        value["markers"] = Value::Array(self.markers);
        value["captures"] = Value::Array(self.captures);
        value["threads"] = Value::Array(self.threads);
        value["gaps"] = Value::Array(self.gaps);
        value["coverage"] = Value::Array(self.coverage);
        value
    }
}

#[derive(Default)]
struct Session {
    first: Option<At>,
    last: u64,
    thread: String,
    facts: Value,
    workers: BTreeMap<String, At>,
    journals: BTreeMap<String, At>,
    journal_pids: BTreeMap<String, u64>,
    unhydrated: BTreeMap<&'static str, (At, u64)>,
    turns: BTreeMap<String, Value>,
    timing: timing::Timing,
    native: native::Native,
}

impl Session {
    fn bind(&mut self, at: At, thread: &str, report: &mut Report) -> bool {
        if thread.is_empty() {
            return true;
        }
        if self.thread.is_empty() {
            self.thread = thread.to_owned();
        }
        if self.thread != thread {
            report.gap(at, "conflicting_thread", thread);
            return false;
        }
        true
    }

    fn settings(&mut self, turn: &str, at: At, settings: Value) {
        let facts = self.turns.entry(turn.to_owned()).or_default();
        if facts["settings"] != settings {
            if !facts["settings"].is_null() {
                let prior = json!({"line":facts["settings_line"],"settings":facts["settings"]});
                if facts["prior_settings"].is_null() {
                    facts["prior_settings"] = json!([]);
                }
                if let Some(rows) = facts["prior_settings"].as_array_mut() {
                    rows.push(prior);
                }
            }
            facts["settings_line"] = at.line.into();
            facts["settings"] = settings;
        }
    }

    fn finish(mut self, known: &BTreeSet<String>, report: &mut Report) {
        let Some(at) = self.first else { return };
        for (kind, (first, count)) in self.unhydrated {
            report
                .coverage
                .push(first.row(json!({"kind":kind, "thread":self.thread,"count":count})));
        }
        if self.thread.is_empty() {
            report.gap(at, "missing_thread", "");
        }
        if self.facts["session_id"].is_null() {
            report.gap(at, "missing_session_meta", &self.thread);
        }
        for (child, loc) in &self.workers {
            if !known.contains(child) {
                report.coverage(*loc, "worker_not_in_population", child);
            }
        }
        for (turn, facts) in &self.turns {
            if facts["terminal_line"].is_null() {
                let line = facts["start_line"].as_u64().unwrap_or(at.line);
                report.gap(At { line, ..at }, "turn_without_terminal", turn);
            }
        }
        self.native.finish(&self.thread, report);
        self.timing.finish(&self.thread, report);
        self.facts["thread"] = self.thread.into();
        self.facts["turns"] = Value::Object(self.turns.into_iter().collect());
        self.facts["workers"] = json!(self.workers);
        self.facts["journal_clocks"] = json!(self.journals);
        report.threads.push(at.row(self.facts));
    }
}

/// One population per pinned input set. Source indices identify files, not tasks.
#[derive(Default)]
pub struct Population {
    sessions: BTreeMap<usize, Session>,
    journal: journal::Journal,
    report: Report,
}

impl Population {
    pub fn push(&mut self, source: usize, line: u64, row: &Value) {
        let at = At { source, line };
        let report = &mut self.report;
        report.count("rows");
        if row.get("kind").is_some()
            && (row.get("clock_id").is_some() || row.get("lane_seq").is_some())
        {
            self.journal.push(at, row, report);
            return;
        }
        let session = self.sessions.entry(source).or_default();
        session.first.get_or_insert(at);
        if line <= session.last {
            report.gap(at, "source_line_order", "");
        }
        session.last = line;
        if row.get("payload").is_some() {
            session.kd4(at, row, report);
        } else {
            report.count("unclassified_rows");
        }
    }

    pub fn finish(mut self) -> Value {
        let journal = self.journal.finish(&mut self.sessions, &mut self.report);
        let known = self.sessions.values().map(|s| s.thread.clone()).collect();
        let mut turns = BTreeSet::new();
        for session in self.sessions.into_values() {
            if let Some(at) = session.first {
                for turn in session.turns.keys() {
                    if !turns.insert((session.thread.clone(), turn.clone())) {
                        self.report.gap(at, "overlapping_source_turn", turn);
                    }
                }
            }
            session.finish(&known, &mut self.report);
        }
        self.report.finish(journal)
    }
}

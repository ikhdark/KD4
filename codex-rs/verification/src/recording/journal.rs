//! Runtime files are process-global and may be supplied before the rollout.
//! Only scope_bound can associate an opaque operation scope with a turn.

mod segments;
use super::*;

type Scope = (String, String);

#[derive(Default)]
pub(super) struct Journal {
    counts: BTreeMap<String, u64>,
    segments: segments::Segments,
    owners: BTreeMap<Scope, Option<(String, String, u64)>>,
    records: BTreeMap<Scope, Vec<(At, String, Record)>>,
}

enum Record {
    Dispatch { logical: String, owner_ns: u64 },
    LateOutcome { offset_ns: u64, outcome: String },
    Prepared(Value),
    Worker(String),
}

impl Journal {
    pub(super) fn push(&mut self, at: At, row: &Value, report: &mut Report) {
        let kind = key(&row["kind"]);
        let clock = key(&row["clock_id"]);
        let op = key(&row["operation_id"]);
        let scope = key(&row["turn_id"]);
        let data = &row["data"];
        if clock.is_empty() || kind.is_empty() || row["version"] != 1 {
            report.gap(at, "invalid_journal_identity", op);
            return;
        }
        *self.counts.entry(kind.to_owned()).or_default() += 1;
        if !self.segments.accept(at, row, clock, report) {
            return;
        }
        let record = match kind {
            "capture_overflow" => {
                report.gap(at, "journal_overflow", clock);
                return;
            }
            "scope_bound" => {
                if op.is_empty() || scope.is_empty() || id(&row["thread_id"]).is_none() {
                    report.gap(at, "invalid_scope_binding", op);
                    self.owners.insert((clock.to_owned(), op.to_owned()), None);
                    return;
                }
                let Some(origin) = data["origin_ns"].as_u64() else {
                    report.gap(at, "missing_scope_origin", op);
                    return;
                };
                let owner = (key(&row["thread_id"]).to_owned(), scope.to_owned(), origin);
                let key = (clock.to_owned(), op.to_owned());
                if self.owners.insert(key.clone(), Some(owner)).is_some() {
                    self.owners.insert(key, None);
                    report.gap(at, "duplicate_scope_binding", op);
                }
                return;
            }
            "command_prepared" => Record::Prepared(json!({
                "command_sha256":sha(&data["command_sha256"]),
                "configuration_sha256":sha(&data["configuration_sha256"]),
                "input_state_complete":data["input_state_complete"].as_bool()
            })),
            "late_model_attempt_outcome" => {
                let Some(offset_ns) = data["observed_offset_ns"].as_u64().filter(|_| {
                    data["physical_attempt_id"] == op
                        && matches!(key(&data["outcome"]), "success" | "failed" | "cancelled")
                }) else {
                    report.gap(at, "invalid_late_outcome", op);
                    return;
                };
                Record::LateOutcome {
                    offset_ns,
                    outcome: key(&data["outcome"]).to_owned(),
                }
            }
            "model_dispatched" => {
                let Some(owner_ns) = data["owner_at_ns"]
                    .as_u64()
                    .filter(|_| data["physical_attempt_id"] == op)
                else {
                    report.gap(at, "invalid_journal_dispatch", op);
                    return;
                };
                Record::Dispatch {
                    logical: key(&data["sampling_request_id"]).to_owned(),
                    owner_ns,
                }
            }
            "agent_spawned" => Record::Worker(key(&data["child_thread_id"]).to_owned()),
            _ => return,
        };
        self.records
            .entry((clock.to_owned(), scope.to_owned()))
            .or_default()
            .push((at, op.to_owned(), record));
    }

    pub(super) fn finish(
        mut self,
        sessions: &mut BTreeMap<usize, Session>,
        report: &mut Report,
    ) -> Value {
        let segment_count = self.segments.resolve(report);
        for session in sessions.values() {
            for (clock, at) in &session.journals {
                if !self.segments.pids.contains_key(clock) {
                    report.coverage(*at, "journal_not_in_population", clock);
                }
            }
        }
        let mut linked = 0_u64;
        let mut unrelated = 0_u64;
        for (scope, records) in self.records {
            if self.segments.invalid(&scope.0) {
                continue;
            }
            let Some(Some((thread, turn, origin))) = self.owners.get(&scope) else {
                if let Some((at, _, _)) = records.first() {
                    report.gap(*at, "unbound_journal_scope", &scope.1);
                }
                continue;
            };
            let mut matching = sessions
                .values_mut()
                .filter(|s| s.thread == *thread && s.turns.contains_key(turn));
            let Some(session) = matching.next() else {
                unrelated += records.len() as u64;
                continue;
            };
            let clock = session.timing.clocks.get(turn);
            if session
                .journal_pids
                .get(&scope.0)
                .is_some_and(|pid| Some(pid) != self.segments.pids.get(&scope.0))
                || matching.next().is_some()
                || clock.is_none_or(|c| c.domain != scope.0 || c.origin != *origin)
            {
                if let Some((at, _, _)) = records.first() {
                    report.gap(*at, "unverified_journal_clock", turn);
                }
                continue;
            }
            let Some(epoch) = clock.map(|c| c.epoch) else {
                continue;
            };
            let Some(mut anchor) = session.first else {
                continue;
            };
            anchor.line = session.turns[turn]["start_line"]
                .as_u64()
                .unwrap_or(anchor.line);
            for (at, op, record) in records {
                linked += 1;
                match record {
                    Record::Prepared(value) => {
                        if session
                            .native
                            .prepared
                            .insert((turn.clone(), op.clone()), (at, value))
                            .is_some()
                        {
                            report.gap(at, "duplicate_prepared_command", &op);
                        }
                    }
                    Record::Dispatch { logical, owner_ns } => {
                        let start = owner_ns
                            .checked_sub(*origin)
                            .and_then(|ns| i64::try_from(ns / 1_000_000).ok())
                            .and_then(|ms| epoch.checked_add(ms));
                        if let Some(start) = start {
                            session.timing.journal_dispatch(
                                (anchor, at),
                                turn,
                                &logical,
                                &op,
                                start,
                                report,
                            );
                        } else {
                            report.gap(at, "invalid_journal_timestamp", &op);
                        }
                    }
                    Record::LateOutcome { offset_ns, outcome } => {
                        if let Ok(ms) = i64::try_from(offset_ns / 1_000_000)
                            && let Some(end) = epoch.checked_add(ms)
                        {
                            session
                                .timing
                                .journal_end(at, turn, &op, end, outcome, report);
                        } else {
                            report.gap(at, "invalid_journal_timestamp", &op);
                        }
                    }
                    Record::Worker(child) => {
                        session.workers.entry(child).or_insert(at);
                    }
                }
            }
        }
        json!({"counts":self.counts,"segments":segment_count,"linked_observations":linked,"outside_selected_turns":unrelated})
    }
}

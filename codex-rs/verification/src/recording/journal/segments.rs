//! Lane sequence starts at one in *each* rollover segment. Validate its
//! local order as it streams and join adjacent segments in numeric order,
//! independent of input file order. Non-selected prefixes are not a clean zero.
use super::*;

#[derive(Default)]
pub(super) struct Segments {
    pub(super) pids: BTreeMap<String, u64>,
    files: BTreeMap<usize, (String, String, u64)>,
    by_lane: BTreeMap<(String, String), BTreeMap<u64, Segment>>,
    invalid: BTreeSet<String>,
}

struct Segment {
    first: At,
    prior: Option<String>,
    head: (u64, u64),
    last: (u64, u64),
    length: u64,
}

impl Segments {
    pub(super) fn accept(&mut self, at: At, row: &Value, clock: &str, report: &mut Report) -> bool {
        if self.invalid.contains(clock) {
            return false;
        }
        if self.observe(at, row, clock).is_none() {
            self.invalid.insert(clock.to_owned());
            report.gap(at, "invalid_journal_identity_sequence_or_clock", clock);
            return false;
        }
        true
    }

    fn observe(&mut self, at: At, row: &Value, clock: &str) -> Option<()> {
        let pid = row["pid"].as_u64().filter(|pid| *pid != 0)?;
        let lane = id(&row["journal_lane"])?;
        let index = match row.get("journal_segment") {
            None => 0,
            Some(n) => n.as_u64()?,
        };
        let prior = match &row["previous_segment_last_id"] {
            Value::Null => None,
            v => Some(id(v)?),
        };
        let ordered = row["at_ns"].as_u64()?;
        let seq = row["seq"].as_u64().filter(|n| *n > 0)?;
        if row["occurred_at_ns"].as_u64()? > ordered
            || (index == 0) != prior.is_none()
            || id(&row["id"])?.strip_prefix(clock)?.strip_prefix(':')? != seq.to_string()
            || self.pids.get(clock).is_some_and(|p| *p != pid)
        {
            return None;
        }
        let key = self
            .files
            .entry(at.source)
            .or_insert_with(|| (clock.to_owned(), lane.to_owned(), index));
        if key.0 != clock || key.1 != lane || key.2 != index {
            return None;
        }
        if !self.pids.contains_key(clock) {
            self.pids.insert(clock.to_owned(), pid);
        }
        let lanes = self
            .by_lane
            .entry((key.0.clone(), key.1.clone()))
            .or_default();
        let segment = lanes.entry(index).or_insert_with(|| Segment {
            first: at,
            prior: prior.map(str::to_owned),
            head: (ordered, seq),
            last: (0, 0),
            length: 0,
        });
        segment.length += 1;
        if at.source != segment.first.source
            || segment.prior.as_deref() != prior
            || row["lane_seq"].as_u64() != Some(segment.length)
            || ordered < segment.last.0
            || lane == "runtime" && seq <= segment.last.1
        {
            return None;
        }
        segment.last = (ordered, seq);
        Some(())
    }

    pub(super) fn resolve(&mut self, report: &mut Report) -> usize {
        let mut count = 0;
        for ((clock, lane), parts) in &self.by_lane {
            count += parts.len();
            let mut previous: Option<(u64, &Segment)> = None;
            for (&index, segment) in parts {
                if let Some((n, prior)) = previous {
                    if n.checked_add(1) != Some(index)
                        || segment.prior.as_deref()
                            != Some(format!("{clock}:{}", prior.last.1).as_str())
                        || segment.head.0 < prior.last.0
                        || lane == "runtime" && segment.head.1 <= prior.last.1
                    {
                        report.gap(segment.first, "journal_segment_chain_mismatch", clock);
                        self.invalid.insert(clock.clone());
                    }
                } else if index != 0 {
                    report.coverage(segment.first, "journal_prefix_not_selected", clock);
                }
                previous = Some((index, segment));
            }
        }
        count
    }
    pub(super) fn invalid(&self, clock: &str) -> bool {
        self.invalid.contains(clock)
    }
}

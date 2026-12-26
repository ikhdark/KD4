//! A verification session owns one finite, authorized recipe. It never launches
//! commands. Each transition consumes a new process observation from the host.
pub(crate) mod build;
pub(crate) mod coverage;
mod gap_discovery;
pub(crate) mod identity;
mod receipt;
mod recording;
mod sources;

use crate::FeatureStatus;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

pub(crate) use receipt::CaseFailure;
pub(crate) use receipt::IncompleteKind;
pub(crate) use receipt::WorkloadSettlement;
pub use sources::VerifiedBinding;

const MISSING_ABSENCE: &str = "absent paths must be absolute and confirmed missing";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Expected {
    Stdout(String),
    StdoutSha256(String),
    SnapshotSha256(String),
    ProfiledStdout(String),
}

impl Expected {
    /// Whether this states the whole standard output, not one value inside it.
    fn states_output(&self) -> bool {
        !matches!(self, Self::SnapshotSha256(_))
    }
}

/// Marks a case whose stated result differs from the old program's.
pub(crate) const CHANGED_FROM_BASELINE: &str = "changed_from_baseline";

/// The parts of a program's result that a case can state.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Observable {
    Stdout,
    Stderr,
    ExitCode,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    id: String,
    args: Vec<String>,
    #[serde(default)]
    exit_code: i32,
    expected: Option<Expected>,
    /// Complete error output. `expected` describes standard output only.
    expected_stderr: Option<String>,
    #[serde(default, rename = "forGaps")]
    follow_up: Vec<String>,
    #[serde(default)]
    observe: BTreeMap<String, Value>,
    #[serde(default)]
    control: bool,
    stages: Option<String>,
    #[serde(default)]
    isolates: Vec<String>,
    #[serde(skip)]
    origin: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub feature: String,
    pub target: String,
    pub workdir: Option<String>,
    pub baseline: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub absent: Vec<String>,
    pub runs: Option<usize>,
    #[serde(default)]
    coverage: BTreeMap<String, String>,
    #[serde(default)]
    minimum: BTreeMap<String, u64>,
    pub cases: Vec<Case>,
    pub recording: Option<crate::recorded::Query>,
    pub recorded_program: Option<String>,
    pub recorded_cwd: Option<String>,
    #[serde(default)]
    pub recorded_commands: Vec<crate::recorded::Locator>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Pin {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Arm {
    Baseline,
    Target,
}

#[derive(Clone, Debug, Serialize)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: String,
    pub exit_code: i32,
    arm: Arm,
    run: usize,
    case: usize,
}

#[derive(Debug)]
pub struct Observation {
    pub call_id: String,
    pub exit_code: i32,
    pub elapsed_ms: f64,
    pub cpu_time_ms: Option<u64>,
    pub peak_working_set_bytes: Option<u64>,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout: Option<Vec<u8>>,
    pub artifact: Option<String>,
}

struct PartialPair {
    launch: Launch,
    observation: Value,
}

pub struct Session {
    binding: Binding,
    runs: usize,
    round: usize,
    remaining: BTreeSet<usize>,
    queue: VecDeque<Launch>,
    pending: Option<PartialPair>,
    pub pins: Vec<Pin>,
    rows: Vec<Value>,
    gaps: Vec<Value>,
    covered: BTreeMap<String, BTreeSet<usize>>,
    sources: sources::SourceCoverage,
    pub(crate) build_binding: Option<build::BuildBinding>,
    isolation: BTreeSet<String>,
    previous: BTreeMap<(Arm, usize), (String, String, i32)>,
    observed: BTreeSet<String>,
    population: Option<Value>,
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Binding {
    fn absences_hold(&self) -> bool {
        sources::absences_hold(&self.absent)
    }

    pub fn files(&self) -> Vec<String> {
        let mut names = vec![self.target.clone()];
        if let Some(baseline) = &self.baseline {
            names.push(baseline.clone());
        }
        for path in &self.inputs {
            if !names.contains(path) {
                names.push(path.clone());
            }
        }
        names
    }

    pub fn preflight(&self) -> Result<(), String> {
        if self.feature.trim().is_empty()
            || self.cases.is_empty()
            || self
                .files()
                .iter()
                .any(|name| !std::path::Path::new(name).is_absolute())
            || self
                .baseline
                .as_ref()
                .is_some_and(|s| same_path(s, &self.target))
            || self
                .workdir
                .iter()
                .chain(&self.recorded_cwd)
                .any(|v| !std::path::Path::new(v).is_absolute())
            || self.recording.is_some() != self.recorded_program.is_some()
            || self.recording.is_none()
                && (self.recorded_cwd.is_some() || !self.recorded_commands.is_empty())
        {
            return Err("supply cases, absolute target, working directory and inputs, and a separate baseline".into());
        }
        if !self.absences_hold() {
            return Err(MISSING_ABSENCE.into());
        }
        if self.runs == Some(0) {
            return Err("invalid run count".into());
        }
        self.validate()?;
        for c in &self.cases {
            for program in std::iter::once(&self.target)
                .chain(&self.baseline)
                .chain(&self.recorded_program)
            {
                if crate::assurance::check_only(program, &c.args) {
                    return Err("a compiler, static check, opaque launcher or Git cannot be a behavioral workload".into());
                }
            }
        }
        Ok(())
    }

    pub fn begin(
        mut self,
        pins: Vec<Pin>,
        cwd: String,
        scan: Option<crate::recorded::Scan>,
    ) -> Result<Session, String> {
        self.preflight()?;
        let files = self.files();
        if files.len() != pins.len()
            || files
                .iter()
                .zip(&pins)
                .any(|(name, p)| name != &p.path || !valid_digest(&p.sha256))
        {
            return Err("missing or mismatched workload pins".into());
        }
        self.workdir = Some(cwd.clone());
        let mut gaps = Vec::new();
        let population = self.bind_recording(scan, &mut gaps)?;
        let runs = self
            .runs
            .unwrap_or(if self.baseline.is_some() { 3 } else { 1 });
        self.cases
            .sort_by_key(|c| (!c.isolates.is_empty(), !c.follow_up.is_empty(), !c.control));
        let sources = sources::SourceCoverage::new(&self);
        let mut session = Session {
            binding: self,
            runs,
            round: 0,
            remaining: BTreeSet::new(),
            queue: VecDeque::new(),
            pins,
            pending: None,
            rows: vec![],
            gaps,
            covered: BTreeMap::new(),
            sources,
            build_binding: None,
            isolation: BTreeSet::new(),
            previous: BTreeMap::new(),
            observed: BTreeSet::new(),
            population,
        };
        session.schedule();
        Ok(session)
    }
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    a.replace('/', "\\")
        .eq_ignore_ascii_case(&b.replace('/', "\\"))
}

impl Session {
    // Only materialize the current pair. Reconsider earlier isolations when a
    // later probe exposes a competing cause, without repeating settled work.
    fn schedule(&mut self) {
        if !self.queue.is_empty() || self.binding.cases.is_empty() {
            return;
        }
        loop {
            let eligible = self.remaining.iter().copied().find(|&i| {
                let c = &self.binding.cases[i];
                (c.follow_up.is_empty()
                    || c.follow_up.iter().any(|key| {
                        !self
                            .covered
                            .get(key)
                            .is_some_and(|runs| runs.contains(&self.round))
                    }))
                    && (c.isolates.is_empty()
                        || c.isolates.iter().any(|key| self.isolation.contains(key)))
            });
            if let Some(case) = eligible {
                self.remaining.remove(&case);
                let c = &self.binding.cases[case];
                let launch = |program: &String, arm| Launch {
                    program: program.clone(),
                    args: c.args.clone(),
                    workdir: self.binding.workdir.clone().unwrap_or_default(),
                    exit_code: c.exit_code,
                    arm,
                    run: self.round,
                    case,
                };
                self.queue
                    .push_back(launch(&self.binding.target, Arm::Target));
                if let Some(base) = &self.binding.baseline {
                    let old = launch(base, Arm::Baseline);
                    if self.round % 2 == 1 {
                        self.queue.push_front(old);
                    } else {
                        self.queue.push_back(old);
                    }
                }
                return;
            }
            if self.round == self.runs {
                return;
            }
            self.round += 1;
            self.isolation.clear();
            self.remaining = (0..self.binding.cases.len()).collect();
        }
    }

    pub(super) fn outstanding(&self) -> usize {
        self.queue.len() + self.remaining.len()
    }

    pub(crate) fn absences_hold(&self) -> bool {
        self.binding.absences_hold()
    }

    pub(crate) fn feature(&self) -> &str {
        &self.binding.feature
    }

    pub fn current(&self) -> Option<&Launch> {
        self.queue.front()
    }

    pub fn observe(&mut self, observation: Observation) -> Result<(), String> {
        if observation.call_id.is_empty()
            || !self.observed.insert(observation.call_id.clone())
            || !valid_digest(&observation.stdout_sha256)
            || !valid_digest(&observation.stderr_sha256)
            || !observation.elapsed_ms.is_finite()
            || observation.elapsed_ms < 0.0
        {
            return Err("invalid or reused process evidence".into());
        }
        let launch = self.queue.pop_front().ok_or("no armed command")?;
        let c = &self.binding.cases[launch.case];
        let mut row = observation.evidence();
        let consumer = if let Some(Expected::ProfiledStdout(_)) = &c.expected {
            let (stdout, profile) = crate::measurement::consumer(
                observation.stdout.as_deref(),
                observation.elapsed_ms,
            )?;
            row["profile"] = profile;
            row["consumer_stdout_sha256"] =
                hex::encode(sha2::Sha256::digest(stdout.as_bytes())).into();
            Some(stdout)
        } else {
            None
        };
        if launch.arm == Arm::Target {
            self.binding
                .evaluate(c, &observation, &mut row, consumer.as_deref());
        }
        // An unstable old program cannot show what the new one changed.
        let result = (
            comparison_hash(&row).to_owned(),
            observation.stderr_sha256,
            observation.exit_code,
        );
        let first = self
            .previous
            .entry((launch.arm, launch.case))
            .or_insert_with(|| result.clone());
        if *first != result {
            row["unstable"] = true.into();
        }
        if self.binding.baseline.is_some() {
            if let Some(prior) = self.pending.take() {
                if launch.arm == Arm::Baseline {
                    row = c.attach(prior.observation, row);
                } else {
                    row = c.attach(row, prior.observation);
                }
            } else {
                self.pending = Some(PartialPair {
                    launch,
                    observation: row,
                });
                return Ok(());
            }
        }
        row["id"] = json!(c.id);
        row["args"] = json!(c.args);
        row["run"] = launch.run.into();
        row["expected_exit"] = launch.exit_code.into();
        if !c.origin.is_empty() {
            row["recorded"] = json!(c.origin);
        }
        if row["matched"] == true && row.get("missed").is_none() && row["unstable"] != true {
            if row["consumer_observed"] == true {
                self.sources.record_entry(&self.binding, c, launch.run);
            }
            if let Some(values) = row["observed"].as_object() {
                for (key, v) in values {
                    if v.as_u64().is_some_and(|count| {
                        count >= self.binding.minimum.get(key).copied().unwrap_or(1)
                    }) {
                        self.covered
                            .entry(key.clone())
                            .or_default()
                            .insert(launch.run);
                        if row["consumer_observed"] == true {
                            self.sources
                                .record_hit(key, &self.binding, c, launch.run);
                        }
                    }
                }
            }
            if let Some(next) = row["profile"]["next"].as_str() {
                self.isolation.insert(next.to_owned());
            }
        }
        self.rows.push(row);
        self.schedule();
        Ok(())
    }
}

fn comparison_hash(row: &Value) -> &str {
    row.get("consumer_stdout_sha256")
        .unwrap_or(&row["stdout_sha256"])
        .as_str()
        .expect("process receipt has a validated digest")
}

impl Case {
    /// The case decides every part it states in full. The old program decides
    /// the rest, so a difference the case does not state is still a regression.
    fn attach(&self, mut row: Value, old: Value) -> Value {
        let output = self.expected.as_ref().is_some_and(Expected::states_output);
        let errors = self.expected_stderr.is_some();
        let differences = [
            (
                Observable::Stdout,
                comparison_hash(&row) != comparison_hash(&old),
                output,
            ),
            (
                Observable::Stderr,
                old["stderr_sha256"] != row["stderr_sha256"],
                errors,
            ),
            (
                Observable::ExitCode,
                old["exit_code"] != row["exit_code"],
                output || errors,
            ),
        ];
        let changed = differences.iter().filter(|(_, differs, _)| *differs);
        if changed.clone().any(|(_, _, stated)| !stated) {
            row["matched"] = false.into();
        } else if row["matched"] == true {
            let changed = changed.map(|(part, ..)| *part).collect::<Vec<_>>();
            if !changed.is_empty() {
                row[CHANGED_FROM_BASELINE] = json!(changed);
            }
        }
        if old["unstable"] == true {
            row["unstable"] = true.into();
        }
        row["baseline"] = old;
        row
    }
}

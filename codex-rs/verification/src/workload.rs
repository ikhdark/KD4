//! A verification session owns one finite, authorized recipe. It never launches
//! commands. Each transition consumes a new process observation from the host.
pub(crate) mod build;
mod completed_request;
pub(crate) mod coverage;
mod gap_discovery;
pub(crate) mod identity;
pub(crate) mod installed;
mod receipt;
mod sources;
mod witness;

use crate::FeatureStatus;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use sha2::Digest;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

pub(crate) use receipt::CaseFailure;
pub(crate) use receipt::IncompleteKind;
pub(crate) use receipt::WorkloadSettlement;
pub use installed::Installed;
pub(crate) use sources::VerifiedBinding;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    /// The complete standard output.
    stdout: String,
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
    #[serde(default)]
    observe: BTreeMap<String, Value>,
    #[serde(default)]
    control: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    witness: Option<witness::Witness>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub feature: String,
    obligation_id: Option<String>,
    pub target: String,
    pub workdir: Option<String>,
    #[serde(default)]
    pub inputs: Vec<String>,
    pub runs: Option<usize>,
    #[serde(default)]
    coverage: BTreeMap<String, String>,
    pub cases: Vec<Case>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct Pin {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: String,
    pub exit_code: i32,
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

pub struct Session {
    binding: Binding,
    runs: usize,
    /// The next command to run. Nothing is left once every case ran in every round.
    current: Option<Launch>,
    pub pins: Vec<Pin>,
    rows: Vec<Value>,
    covered: BTreeMap<String, BTreeSet<usize>>,
    sources: sources::SourceCoverage,
    pub(crate) build_binding: Option<build::BuildBinding>,
    previous: BTreeMap<usize, (String, String, i32)>,
    observed: BTreeSet<String>,
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Binding {
    pub fn files(&self) -> Vec<String> {
        let mut names = vec![self.target.clone()];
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
                .workdir
                .iter()
                .any(|v| !std::path::Path::new(v).is_absolute())
        {
            return Err("supply cases and an absolute target, working directory and inputs".into());
        }
        if self.runs == Some(0) {
            return Err("invalid run count".into());
        }
        self.validate()?;
        if self
            .cases
            .iter()
            .any(|c| crate::assurance::check_only(&self.target, &c.args))
        {
            return Err("a test, compiler, static check, version or help call, opaque launcher or Git cannot be a behavioral workload".into());
        }
        Ok(())
    }

    pub fn begin(mut self, pins: Vec<Pin>, cwd: String) -> Result<Session, String> {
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
        self.workdir = Some(cwd);
        self.cases.sort_by_key(|c| !c.control);
        let sources = sources::SourceCoverage::new(&self);
        Ok(Session {
            current: Some(self.launch(1, 0)),
            runs: self.runs.unwrap_or(1),
            binding: self,
            pins,
            rows: vec![],
            covered: BTreeMap::new(),
            sources,
            build_binding: None,
            previous: BTreeMap::new(),
            observed: BTreeSet::new(),
        })
    }

    fn launch(&self, run: usize, case: usize) -> Launch {
        let c = &self.cases[case];
        Launch {
            program: self.target.clone(),
            args: c.args.clone(),
            workdir: self.workdir.clone().unwrap_or_default(),
            exit_code: c.exit_code,
            run,
            case,
        }
    }
}

pub(crate) fn same_path(a: &str, b: &str) -> bool {
    identity::path_key(a) == identity::path_key(b)
}

impl Session {
    /// Every case runs once in each round, controls first.
    fn after(&self, done: &Launch) -> Option<Launch> {
        if done.case + 1 < self.binding.cases.len() {
            Some(self.binding.launch(done.run, done.case + 1))
        } else {
            (done.run < self.runs).then(|| self.binding.launch(done.run + 1, 0))
        }
    }

    pub(crate) fn feature(&self) -> &str {
        &self.binding.feature
    }

    pub fn current(&self) -> Option<&Launch> {
        self.current.as_ref()
    }

    pub(crate) fn current_case_id(&self) -> Option<&str> {
        Some(self.binding.cases.get(self.current()?.case)?.id.as_str())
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
        let launch = self.current.take().ok_or("no armed command")?;
        let c = &self.binding.cases[launch.case];
        let mut row = observation.evidence();
        let stable = self.binding.evaluate(c, &observation, &mut row);
        let result = (
            stable.unwrap_or(observation.stdout_sha256),
            observation.stderr_sha256,
            observation.exit_code,
        );
        let first = self
            .previous
            .entry(launch.case)
            .or_insert_with(|| result.clone());
        if *first != result {
            row["unstable"] = true.into();
            if let Some(fields) = row.as_object_mut() {
                fields.remove("consumer_observed");
            }
        }
        row["id"] = json!(c.id);
        row["args"] = json!(c.args);
        row["run"] = launch.run.into();
        row["expected_exit"] = launch.exit_code.into();
        if row["matched"] == true && row.get("missed").is_none() && row["unstable"] != true {
            if row["consumer_observed"] == true {
                self.sources.record_result(&self.binding, c, launch.run);
            }
            if let Some(values) = row["observed"].as_object() {
                for (key, v) in values {
                    if v.as_u64().is_some_and(|count| count > 0) {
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
        }
        self.rows.push(row);
        self.current = self.after(&launch);
        Ok(())
    }
}

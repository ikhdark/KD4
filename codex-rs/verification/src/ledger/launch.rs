//! Typed identities for workload launches; collection options are not process inputs.

use crate::workload::Launch;
use crate::workload::build::Build;
use crate::workload::identity::Identity;
use crate::workload::identity::endpoint;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use std::collections::BTreeMap;

pub(super) fn digest(value: &impl Serialize) -> Option<Identity> {
    Some(sha2::Sha256::digest(serde_json::to_vec(value).ok()?).into())
}

/// Only the direct argv form is repeatable. Unknown fields, shell forms, stall
/// policy and approval overrides cannot match a case with the default policy.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseRequest {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    workdir: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    tty: bool,
    #[serde(default)]
    pipe_stdin: bool,
    login: Option<bool>,
    #[serde(rename = "yield_time_ms")]
    _wait: Option<u64>,
    #[serde(rename = "max_output_tokens")]
    _display_limit: Option<usize>,
    #[serde(rename = "quiet_on_success")]
    _quiet: Option<bool>,
    #[serde(rename = "artifact_only_on_success")]
    _artifact: Option<bool>,
}

pub(super) struct ExpectedLaunch {
    program: String,
    args: Vec<String>,
    workdir: String,
}

impl From<&Launch> for ExpectedLaunch {
    fn from(launch: &Launch) -> Self {
        Self {
            program: launch.program.clone(),
            args: launch.args.clone(),
            workdir: launch.workdir.clone(),
        }
    }
}

impl From<&Build> for ExpectedLaunch {
    fn from(build: &Build) -> Self {
        Self {
            program: build.program.clone(),
            args: build.args.clone(),
            workdir: build.workdir.clone().unwrap_or_default(),
        }
    }
}

impl ExpectedLaunch {
    fn matches_argv(&self, program: &str, args: &[String], cwd: &str) -> bool {
        args == self.args.as_slice()
            && endpoint(program) == endpoint(&self.program)
            && endpoint(cwd) == endpoint(&self.workdir)
    }

    pub(super) fn matches_request(&self, arguments: &str) -> bool {
        serde_json::from_str::<CaseRequest>(arguments).is_ok_and(|given| {
            given.env.is_empty()
                && !given.tty
                && !given.pipe_stdin
                && given.login != Some(true)
                && self.matches_argv(&given.program, &given.args, &given.workdir)
        })
    }

    pub(super) fn matches(&self, command: &[String], cwd: &str) -> bool {
        command.split_first().is_some_and(|(program, args)| self.matches_argv(program, args, cwd))
    }
}

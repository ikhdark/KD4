use std::path::{Path, PathBuf};

use codex_utils_path_uri::PathUri;
use codex_utils_pty::process_observation::{ProcessProvenance, ProcessRole};
use codex_verification::reconciliation::matches_resolution;

use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;

use super::Observations;
use super::TurnLedger;
use super::bounded;
use super::can_read;
use super::readback::{composed_operation, observe, postimages};

pub(crate) struct Probe {
    version: u64,
    cwd: PathBuf,
    program: PathBuf,
    expected: String,
    observations: Observations,
}

/// Acquire current source and executable fingerprints, without starting the
/// registered program or granting its execution any special authority.
/// A branch must be a synchronous direct native exec (also via Code Mode
/// `program`/`args`) in the selected checkout root, not a shell wrapper,
/// build, search, model assertion, or historical command. `Probe::settle` checks
/// complete exact streams, exit zero, empty stderr, and one stdout line equal
/// to the resolved path. Both default and explicit evidence must remain current.
pub(crate) async fn begin_probe(
    turn: &TurnContext,
    cwd: &Path,
    command: &[String],
) -> Option<Probe> {
    if !can_read(turn) {
        return None;
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, matches, entries) = {
        let pending = state.0.pending();
        let hits = pending.entries.iter().enumerate().filter_map(|(index, entry)| {
            entry.proof.as_ref()?;
            Some((index, entry.id, entry.intent.operation.as_ref()?))
        }).flat_map(|(index, id, op)| {
            op.contracts.iter().enumerate().filter_map(move |(contract, spec)| {
                if op.root != cwd {
                    return None;
                }
                spec.branches().into_iter()
                    .find(|(_, argv, _)| command == *argv)
                    .map(|(branch, _, expected)| ((id, contract, branch), expected.to_owned(), index))
            })
        });
        let matches: Vec<_> = hits.collect();
        // Ordinary commands cannot contribute a layout receipt. Avoid copying
        // all pending intents and endpoints under the ledger lock for them.
        if matches.is_empty() {
            return None;
        }
        (pending.version, matches, pending.entries.clone())
    };
    let expected = matches.first()?.1.clone();
    // A move and a follow-up default edit may produce separate obligations
    // for one consumer. Credit the same output only to independently
    // reconciled obligations that expect exactly those bytes.
    if matches.iter().any(|(_, output, _)| output != &expected) {
        return None;
    }
    let root = cwd.to_path_buf();
    let observations = bounded(move || {
        let inputs = postimages(&entries, &root).ok()?;
        let mut observations = Observations::new();
        let mut revisions = std::collections::BTreeMap::new();
        for (key, _, index) in matches {
            let revision = revisions.entry(index).or_insert_with(|| {
                let operation = composed_operation(&entries, index)?;
                let mut issues = Vec::new();
                let (revision, gap) = observe(&operation, Some(inputs.revision), &mut issues);
                (gap.is_none() && issues.is_empty()).then_some(revision)
            });
            if let Some(revision) = *revision {
                observations.insert(key, revision);
            }
        }
        Some(observations)
    }).await??;
    (!observations.is_empty()).then_some(Probe {
        version, cwd: cwd.to_path_buf(), program: PathBuf::from(command.first()?), expected, observations,
    })
}

impl Probe {
    fn matches_launch(&self, response: &ExecCommandToolOutput) -> bool {
        let Some(receipt) = &response.environment_receipt else { return false; };
        if receipt.requested_root_starts_observed != 1 || receipt.dropped_details != 0 {
            return false;
        }
        let mut roots = receipt.roots.iter().filter(|start| start.role == ProcessRole::RequestedRoot);
        let (Some(start), None) = (roots.next(), roots.next()) else { return false; };
        let (Some(env), Some(image)) = (&start.environment, &start.resolved_executable) else {
            return false;
        };
        start.provenance == ProcessProvenance::LocalOsCreation && start.os_pid.is_some()
            && env.launcher_kind == "direct_executable" && env.shell.is_none()
            && PathUri::parse(&env.cwd).ok().and_then(|cwd| cwd.to_abs_path().ok())
                .is_some_and(|cwd| cwd.as_path() == self.cwd)
            && dunce::simplified(Path::new(image)) == dunce::simplified(&self.program)
    }

    pub(crate) fn settle(self, turn: &TurnContext, response: &ExecCommandToolOutput) {
        let accepted = response.process_exited && response.process_id.is_none()
            && response.exit_code == Some(0) && response.terminal_success() == Some(true)
            && self.matches_launch(response)
            && response.process_output.as_ref().is_some_and(|output| {
                output.output_closed && output.streams_are_exact
                    && matches_resolution(&self.expected, &output.stdout, &output.stderr)
            });
        if let Some(state) = turn.extension_data.get::<TurnLedger>() {
            let mut pending = state.0.pending();
            if pending.version == self.version {
                // A later negative observation must not leave a previous pass live.
                for (key, revision) in self.observations {
                    if accepted {
                        pending.observed.insert(key, revision);
                    } else {
                        pending.observed.remove(&key);
                    }
                }
                pending.observation_version = pending.observation_version.saturating_add(1);
            }
        }
    }
}

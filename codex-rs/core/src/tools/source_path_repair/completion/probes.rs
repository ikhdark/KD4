use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::Probe;
use super::TurnLedger;
use super::bounded;
use super::can_read;
use super::composed_operation;
use super::observe;
use super::rust_cargo_proof;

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
                spec.branches().into_iter().enumerate()
                    .find(|(_, (argv, _))| command == *argv)
                    .map(|(branch, (_, expected))| ((id, contract, branch == 1), expected.to_owned(), index))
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
    let observations = bounded(move || matches.into_iter().filter_map(|(key, _, index)| {
        let operation = composed_operation(&entries, index)?;
        let mut issues = Vec::new();
        let (revision, gap) = observe(&operation, true, &mut issues);
        (gap.is_none() && issues.is_empty()).then_some((key, revision))
    }).collect::<Vec<_>>()).await?;
    (!observations.is_empty()).then_some(Probe { version, expected, observations })
}

impl Probe {
    pub(crate) fn settle(self, turn: &TurnContext, response: &ExecCommandToolOutput) {
        if !response.process_exited || response.process_id.is_some()
            || response.exit_code != Some(0) || response.sandbox_denied || response.error.is_some()
        {
            return;
        }
        let Some(output) = response.process_output.as_ref()
            .filter(|output| output.output_closed && output.streams_are_exact)
        else { return; };
        let expected = self.expected.as_bytes();
        if !output.stderr.is_empty()
            || ![Some(output.stdout.as_slice()), output.stdout.strip_suffix(b"\r\n"), output.stdout.strip_suffix(b"\n")]
                .into_iter().any(|line| line == Some(expected))
        {
            return;
        }
        if let Some(state) = turn.extension_data.get::<TurnLedger>() {
            let mut pending = state.0.pending();
            if pending.version == self.version {
                pending.observed.extend(self.observations);
            }
        }
    }
}

/// Bind to the original native launch, before Cargo can consume source inputs.
pub(crate) async fn begin_cargo_probe(
    turn: &TurnContext,
    cwd: &Path,
    command: &[String],
    environment: &HashMap<String, String>,
) -> Option<CargoProbe> {
    if !can_read(turn) || command.get(1).is_none_or(|part| part != "check") {
        return None;
    }
    let state = turn.extension_data.get::<TurnLedger>()?;
    let (version, affected) = {
        let pending = state.0.pending();
        let affected = pending.entries.iter()
            .filter(|entry| entry.proof.is_some())
            .filter_map(|entry| entry.intent.operation.as_ref())
            .flat_map(|op| op.rust_consumer_groups().remove(cwd).into_iter().flatten())
            .collect::<BTreeSet<_>>();
        (pending.version, affected)
    };
    if affected.is_empty() {
        return None;
    }
    let root = cwd.to_path_buf();
    let workspace = root.clone();
    let command = command.to_vec();
    let cargo = PathBuf::from(command.first()?);
    let environment = environment.clone();
    let (affected, snapshot, source_lease) = bounded(move || {
        let (snapshot, source_lease) =
            rust_cargo_proof::capture(&workspace, &command, &environment, &affected)?;
        Some((affected, snapshot, source_lease))
    }).await??;
    Some(CargoProbe { version, root, cargo, affected, snapshot, source_lease })
}

#[derive(Debug)]
pub(crate) struct CargoProbe {
    version: u64,
    root: PathBuf,
    cargo: PathBuf,
    affected: BTreeSet<String>,
    snapshot: rust_cargo_proof::Snapshot,
    source_lease: rust_cargo_proof::SourceLease,
}

impl CargoProbe {
    pub(crate) async fn settle(
        self,
        turn: &TurnContext,
        launch: Option<codex_utils_pty::process_observation::ProcessStartSnapshot>,
        output: Arc<crate::unified_exec::ProcessOutputSnapshot>,
    ) {
        let Some(launch) = launch else { return; };
        if launch.requested_root_starts_observed != 1 || launch.dropped_details != 0
            || !output.output_closed || !output.streams_are_exact
        {
            return;
        }
        let Some(image) = launch.roots.iter()
            .find(|start| start.role == codex_utils_pty::process_observation::ProcessRole::RequestedRoot)
            .filter(|start| start.os_pid.is_some())
            .and_then(|start| start.resolved_executable.as_ref())
        else { return; };
        let image = PathBuf::from(image);
        let Self { version, root, cargo, affected, snapshot, source_lease } = self;
        let snapshot = bounded(move || {
            let _source_lease = source_lease;
            let actual = std::fs::canonicalize(image).ok()?;
            if std::fs::canonicalize(cargo).ok()? != actual
                || !snapshot.accept(&output.stdout) || !snapshot.is_current()
            {
                return None;
            }
            Some(Arc::new(snapshot))
        }).await.flatten();
        if let (Some(state), Some(snapshot)) = (turn.extension_data.get::<TurnLedger>(), snapshot) {
            let mut pending = state.0.pending();
            if pending.version == version {
                pending.cargo.insert(root, (affected, snapshot));
            }
        }
    }
}

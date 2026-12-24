//! Advisory drift after shell work. Never attribute a change to a process or
//! turn a prior read into current verification. Native patch receipts own edits.
use crate::context::{AdditionalContextUserFragment, ContextualUserFragment};
use crate::session::turn_context::TurnContext;
use codex_protocol::models::ResponseItem;
use crate::tool_history::source_path_key;
use std::sync::Arc;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Clone)]
struct Observation {
    path: String,
    uri: String,
    key: String,
    hash: Arc<str>,
    pending: bool,
}

#[derive(Default)]
struct Recent(Mutex<VecDeque<Observation>>);

pub(crate) fn remember(turn: &TurnContext, path: &str, uri: &str, hash: &str) {
    let recent = turn.extension_data.get_or_init(Recent::default);
    let mut sources = recent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = source_path_key(path.as_ref());
    sources.retain(|s| s.key != key);
    sources.push_front(Observation {
        path: path.into(), uri: uri.into(), hash: hash.into(), key, pending: false,
    });
    sources.truncate(32);
}

pub(crate) fn published(turn: &TurnContext, paths: &BTreeSet<PathBuf>) {
    let Some(recent) = turn.extension_data.get::<Recent>() else { return };
    let mut sources = recent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    sources.retain(|s| !paths.iter().any(|p| {
        source_path_key(p) == s.key
            || turn.environments.cwd().is_some_and(|cwd| {
                source_path_key(&cwd.as_path().join(p)) == s.key
            })
    }));
}

pub(crate) fn schedule(
    turn: &TurnContext,
    command: &[String],
    cwd: Option<&std::path::Path>,
    known_write: bool,
) {
    let Some(recent) = turn.extension_data.get::<Recent>() else { return };
    // Match only against authorized snapshots. Never open an operand or
    // treat a basename as evidence about a different directory.
    let wrapped = codex_command_analysis::command_mutation::wrapped_source_hints(command);
    let endpoints = command.iter().skip(1).chain(wrapped.iter().skip(1)).filter_map(|arg| {
        let path = std::path::Path::new(arg);
        if path.is_absolute() {
            Some(source_path_key(path))
        } else {
            Some(source_path_key(&cwd?.join(path)))
        }
    }).collect::<BTreeSet<_>>();
    let mut sources = recent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // A matching operand does not bound the write set (e.g. rustfmt modules).
    for (index, source) in sources.iter_mut().enumerate() {
        source.pending |= endpoints.contains(&source.key) || (known_write && index < 4);
    }
}

pub(crate) async fn reconcile(
    session: &crate::session::session::Session,
    step: &crate::session::step_context::StepContext,
) -> Vec<ResponseItem> {
    use crate::tools::handlers::workspace::compilation;
    let (report, mut shell) = tokio::join!(
        compilation::reconcile(session, &step.turn, step.environments.primary()),
        shell_changes(&step.turn),
    );
    let mut notices = Vec::new();
    if !report.changes.is_empty() || report.incomplete {
        let (notice, delivered) = pack(report.changes, Some(report.incomplete));
        // Don't discard shell observations for omitted entries, or confuse
        // an unavailable shell checksum with a confirmed missing input.
        shell.retain(|row| !delivered.iter().any(|other|
            row["observed_sha256"].is_string()
                && row["previous_sha256"] == other["previous_sha256"]
                && row["observed_sha256"] == other["observed_sha256"]
                && row["path"].as_str().zip(other["path"].as_str()).is_some_and(|(a,b)|
                    source_path_key(a.as_ref()) == source_path_key(b.as_ref()))));
        notices.push(notice);
    }
    if !shell.is_empty() {
        notices.push(pack(shell, None).0);
    }
    notices
}

async fn shell_changes(turn: &TurnContext) -> Vec<serde_json::Value> {
    let Some(recent) = turn.extension_data.get::<Recent>() else { return Vec::new(); };
    let pending = {
        let mut sources = recent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        sources.iter_mut().filter_map(|s| std::mem::take(&mut s.pending).then(|| s.clone()))
            .collect::<Vec<_>>()
    };
    if pending.is_empty() {
        return Vec::new();
    }
    // Bound the whole advisory sweep, not each file independently.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    // The turn can retain its Starting snapshot even after the step read
    // completed. Reuse its existing resolution; never start a new environment.
    let resolved = match turn.environments.starting() {
        Some(starting) => tokio::time::timeout_at(deadline, starting.wait_until_ready())
            .await.ok().and_then(Result::ok),
        None => None,
    };
    let environment = turn.environments.primary().or(resolved.as_ref());
    let mut changes = Vec::new();
    for source in pending {
        let current = tokio::time::timeout_at(deadline,
            crate::tools::handlers::read_file::obligation_source_fingerprint(
                environment, &source.path, "local", &source.uri,
            ),
        ).await.ok().and_then(Result::ok);
        let digest = match current {
            Some(Some(hash)) if hash == source.hash.as_ref() => continue,
            Some(Some(hash)) => Some(hash),
            _ => None,
        };
        let mut sources = recent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A fresh read allocates a distinct Arc even if the bytes are identical.
        let Some(index) = sources.iter().position(|s| Arc::ptr_eq(&s.hash, &source.hash))
            else { continue };
        sources.remove(index);
        changes.push(serde_json::json!({
            "path":source.path, "previous_sha256":source.hash.as_ref(), "observed_sha256":digest,
        }));
    }
    changes
}

fn pack(
    changes: Vec<serde_json::Value>, compilation_incomplete: Option<bool>,
) -> (ResponseItem, Vec<serde_json::Value>) {
    let total = changes.len();
    let encode = |rows: &[serde_json::Value]| {
        let mut value = serde_json::json!({
            "observations":rows, "omitted":total - rows.len(),
            "note":"Historical snapshots only. A null observation is unknown unless marked missing at observation. No attribution or write authority. Refresh affected sources before reuse.",
        });
        if let Some(incomplete) = compilation_incomplete {
            value["incomplete"] = incomplete.into();
            value["compilation_drift"] = if total == 0 {
                "Input recheck incomplete. Do not infer unchanged inputs from the command exit."
            } else {
                "Named inputs differ from admission. The exit describes that run, not the integrated revision. Reconcile affected changes before verifying consumers."
            }.into();
        }
        value.to_string()
    };
    let mut delivered = Vec::new();
    let mut encoded = encode(&delivered);
    for row in changes {
        delivered.push(row);
        let candidate = encode(&delivered);
        if AdditionalContextUserFragment::value_requires_recovery(&candidate) {
            delivered.pop();
        } else {
            encoded = candidate;
        }
    }
    let notice = ContextualUserFragment::into(AdditionalContextUserFragment::new(
        "source_changes".to_string(), encoded,
    ));
    (notice, delivered)
}

//! Names the recorded reads behind a worker's publication, and says where there is none.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use codex_agent_task_store::AttemptId;
use codex_agent_task_store::PartialResultDraft;
use codex_agent_task_store::PartialResultSource;
use codex_apply_patch::SourceHashRef;
use codex_utils_path_uri::PathUri;
use codex_utils_string::is_sha256_hex;

use crate::session::Session;
use crate::session::step_context::StepContext;

const NO_READ: &str = "KD4 recorded no read of it in this task.";
const SEVERAL_REVISIONS: &str = "This task read more than one revision of it.";

fn no_such_read(hash: &str) -> String {
    format!("KD4 recorded no single read of it with the stated hash {hash:.64}.")
}

/// The revisions that an attempt read of each file, under the path relative to its working folder
/// where it has one. Keys compare without case.
type Reads = BTreeMap<String, (String, BTreeSet<String>)>;

/// Completes what the worker declared. Without a declaration, lists the files that it read and
/// names in its text. A hash that no read backs is never passed on as one.
pub(super) async fn complete(
    session: &Session,
    step: &StepContext,
    attempt: AttemptId,
    draft: &mut PartialResultDraft,
) {
    let reads = recorded_reads(session, step, attempt).await;
    if draft.sources.is_empty() {
        let text = comparable(&format!("{}\n{}", draft.summary, draft.evidence));
        draft.sources = reads.iter()
            .filter(|(path, _)| text.contains(path.as_str()))
            .map(|(_, (path, revisions))| source(path.clone(), revisions, None))
            .collect();
        return;
    }
    let folder = step.environments.primary().map(|environment| environment.native_cwd().to_path_buf());
    for declared in &mut draft.sources {
        declared.unconfirmed = None;
        // A full hash can also name something that is not a file.
        if declared.sha256.as_deref().is_some_and(is_sha256_hex) {
            continue;
        }
        let stated = declared.sha256.take().filter(|hash| !hash.trim().is_empty());
        let named = Path::new(&declared.identity);
        let relative = folder.as_deref().and_then(|folder| named.strip_prefix(folder).ok()).unwrap_or(named);
        let empty = BTreeSet::new();
        let revisions = reads.get(&comparable(&relative.to_string_lossy())).map_or(&empty, |(_, revisions)| revisions);
        let completed = source(std::mem::take(&mut declared.identity), revisions, stated.as_deref());
        *declared = completed;
    }
}

fn source(identity: String, revisions: &BTreeSet<String>, stated: Option<&str>) -> PartialResultSource {
    let prefix = stated.map(SourceHashRef::parse);
    let mut matching = revisions.iter().filter(|hash| match &prefix {
        None => true,
        Some(Ok(prefix)) => hash.starts_with(prefix.as_str()),
        Some(Err(_)) => false,
    });
    let (first, second) = (matching.next().cloned(), matching.next());
    let sha256 = if second.is_none() { first } else { None };
    let unconfirmed = sha256.is_none().then(|| match stated {
        Some(stated) => no_such_read(stated),
        None if revisions.is_empty() => NO_READ.to_string(),
        None => SEVERAL_REVISIONS.to_string(),
    });
    PartialResultSource { identity, sha256, unconfirmed }
}

fn comparable(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("./").to_lowercase()
}

async fn recorded_reads(session: &Session, step: &StepContext, attempt: AttemptId) -> Reads {
    let history = session.clone_history().await;
    let ranges = history.tool_history_state_ref()
        .worker_source_ranges(&session.thread_id.to_string(), attempt)
        .unwrap_or_default();
    let folder = step.environments.primary().map(|environment| environment.native_cwd().to_path_buf());
    ranges.into_iter().map(|(uri, revisions)| {
        let path = PathUri::parse(&uri).ok()
            .and_then(|uri| uri.to_abs_path().ok())
            .map_or(uri, |path| {
                let path = path.as_path();
                folder.as_deref().and_then(|folder| path.strip_prefix(folder).ok()).unwrap_or(path)
                    .to_string_lossy().replace('\\', "/")
            });
        // The digest of the file, not of the text that was decoded from it.
        let hashes = revisions.into_keys()
            .map(|revision| revision.source_sha256.unwrap_or(revision.sha256).to_lowercase())
            .collect();
        (comparable(&path), (path, hashes))
    }).collect()
}

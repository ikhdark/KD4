//! What still needs a run, how the model is asked for it once, and what stays on record.

use super::route;
use super::route::ROUTES;
use crate::session::Session;
use crate::session::TurnContext;
use crate::tool_history::CONTEXT_ORIGIN_PREFIX;
use codex_code_mode::VERIFY_FEATURE_GUIDANCE;
use codex_tools::CanonicalToolResult;
use codex_verification::adapter::FileChanges;
use serde_json::Value;
use serde_json::json;
use std::path::Path;
use std::path::PathBuf;

const UNKNOWN: &str =
    "Runtime verification incomplete: changed executable endpoints could not be established. Recover an authoritative edit inventory for the affected scope before claiming coverage.";
const PRIMARY_ENVIRONMENT_MISSING: &str =
    "Runtime verification incomplete: this turn has no primary execution environment. A supported local primary environment is required to recheck the final source inputs.";
const PRIMARY_ENVIRONMENT_NONLOCAL: &str =
    "Runtime verification incomplete: this turn's primary execution environment is not local. This verifier requires a local primary environment to recheck the final source inputs.";

const RUN_REQUIRED: &str = concat!(
    "KD4 harness changes need a run of a program that contains them, on the final source and within the validation policy. No run has covered the listed files yet. ",
    "Reads, compilation, syntax checks and unrelated runs do not count. ",
    "Analyze recorded execution directly or with KDR; use KDB only for authorized binary benchmarks. ",
    "This is asked once. If no authorized route covers a file, say in the answer what stays unverified and why; the answer is then delivered with this gap on record.",
);

const INVENTORY_SOURCE: &str = "unverified_harness_files";
const INVENTORY_POINTER: &str = "/files";
const INLINE_FILES: usize = 12;
const NAMED_FILES: usize = 3;
const PAGE_FILES: usize = 100;

#[derive(Debug)]
pub(crate) enum RuntimeGap {
    MissingBaseline,
    CandidateChanged,
    UnknownEndpoints,
    MissingPrimaryEnvironment,
    NonLocalEnvironment,
    Uncovered(Uncovered),
}

/// Changed files of this checkout that no current run covers.
#[derive(Debug)]
pub(crate) struct Uncovered {
    pub(super) root: PathBuf,
    pub(super) open: FileChanges,
    /// The model was already asked for a run of all of them as they are now. This may
    /// have been an earlier turn of the same unfinished plan.
    pub(super) asked_before: bool,
}

/// Present once this turn asked the model for a run. The next answer is delivered
/// with whatever is still open on record.
struct Asked;

/// Present once this turn asked the model to look at a candidate that had moved on.
struct AskedToRecheck;

/// New instructions are new work, for which the model has not been asked yet.
pub(crate) fn ask_again(turn: &TurnContext) {
    turn.extension_data.remove::<Asked>();
    turn.extension_data.remove::<AskedToRecheck>();
}

impl RuntimeGap {
    /// Whether a finished answer has to wait for this gap. Only a gap that the model
    /// can act on is worth another request, and only once.
    pub(crate) fn holds_answer(&self, turn: &TurnContext) -> bool {
        match self {
            Self::Uncovered(files) => !files.asked_before && turn.extension_data.get::<Asked>().is_none(),
            Self::CandidateChanged => turn.extension_data.get::<AskedToRecheck>().is_none(),
            _ => false,
        }
    }

    /// The request that the model is about to be shown. It uses up this turn's one of its kind.
    pub(crate) async fn ask(&self, session: &Session, turn: &TurnContext) -> String {
        match self {
            Self::Uncovered(files) => {
                turn.extension_data.insert(Asked);
                super::work(turn).record_request(&files.open).await;
            }
            _ => { turn.extension_data.insert(AskedToRecheck); }
        }
        self.request(session).await
    }

    pub(super) async fn request(&self, session: &Session) -> String {
        match self {
            Self::Uncovered(files) => {
                let installed = route::installed(files.open.clone()).await;
                let installed = installed.map(|installed| format!(" {installed}")).unwrap_or_default();
                let files = files.inventory(session).await;
                format!("{RUN_REQUIRED} {ROUTES}{installed} {VERIFY_FEATURE_GUIDANCE}\n{files}")
            }
            _ => self.record(),
        }
    }

    /// What the finished turn keeps, for the user and for later turns.
    pub(crate) fn record(&self) -> String {
        match self {
            Self::MissingBaseline => super::MISSING_BASELINE.into(),
            Self::CandidateChanged => super::CANDIDATE_CHANGED.into(),
            Self::UnknownEndpoints => UNKNOWN.into(),
            Self::MissingPrimaryEnvironment => PRIMARY_ENVIRONMENT_MISSING.into(),
            Self::NonLocalEnvironment => PRIMARY_ENVIRONMENT_NONLOCAL.into(),
            Self::Uncovered(files) => files.record(),
        }
    }
}

impl Uncovered {
    fn names(&self) -> (Vec<String>, Vec<String>) {
        let name = |path: &PathBuf| {
            let path = path.strip_prefix(&self.root).unwrap_or(path);
            path.to_string_lossy().replace('\\', "/")
        };
        (
            self.open.changed.iter().map(name).collect(),
            self.open.removed.iter().map(name).collect(),
        )
    }

    fn record(&self) -> String {
        let (mut files, removed) = self.names();
        files.extend(removed);
        let count = files.len();
        let named = files.iter().take(NAMED_FILES).map(String::as_str).collect::<Vec<_>>().join(", ");
        let more = match count.saturating_sub(NAMED_FILES) {
            0 => String::new(),
            more => format!(" and {more} more"),
        };
        format!(
            "Runtime verification incomplete: no run covered these changed KD4 files on the final source ({count}): {named}{more}."
        )
    }

    /// The files by name. A longer list is kept whole and can be read in pages.
    pub(crate) async fn inventory(&self, session: &Session) -> Value {
        let (changed, removed) = self.names();
        let shown = changed.len().min(INLINE_FILES);
        let shown_removed = removed.len().min(INLINE_FILES - shown);
        let mut view = json!({
            "repository_root": Path::new(&self.root).to_string_lossy(),
            "changed": changed[..shown],
            "removed": removed[..shown_removed],
        });
        let not_shown = changed.len() + removed.len() - shown - shown_removed;
        if not_shown == 0 {
            return view;
        }
        view["not_shown"] = json!(not_shown);
        let rows = |paths: Vec<String>, change: &'static str| {
            paths.into_iter().map(move |path| json!({"path": path, "change": change}))
        };
        let all = CanonicalToolResult::json(json!({
            "files": rows(changed, "changed").chain(rows(removed, "removed")).collect::<Vec<_>>(),
        }));
        let origin = format!("{CONTEXT_ORIGIN_PREFIX}{INVENTORY_SOURCE}");
        // Without the stored list the count above still says that it is incomplete.
        if let Ok(artifact_id) = session.retain_exact_source(&origin, &all).await {
            view["recovery"] = codex_tool_artifacts::recovery_recipe(&artifact_id, [json!({
                "kind": "structured", "format": "json",
                "pointer": INVENTORY_POINTER, "max_rows": PAGE_FILES,
            })]);
        }
        view
    }
}

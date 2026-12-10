//! Model declarations are intent, not grants, receipts, or proof of coverage.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use codex_file_system::ExecutorFileSystem;
use codex_file_system::FileSystemSandboxContext;
use codex_protocol::request_user_input::RequestUserInputQuestion;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::Value;

use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolInvocation;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum QualificationIntent {
    None,
    Verification,
    Benchmark,
    VerificationAndBenchmark,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Handoff {
    RequestUserInput,
    Message,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserDecision {
    id: String,
    question: String,
    reason: String,
    handoff: Handoff,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TurnDeclaration {
    case_scope: Vec<String>,
    qualification_intent: QualificationIntent,
    affected_dependencies: Vec<String>,
    unresolved_user_decisions: Vec<UserDecision>,
}

#[derive(Default)]
pub(crate) struct Observations {
    pub(super) command_dirs: BTreeSet<PathBuf>,
    pub(super) verification: bool,
    pub(super) benchmark: bool,
}

#[derive(Default)]
struct State {
    declaration: Option<(u64, TurnDeclaration)>,
    cases_read: BTreeMap<String, PathUri>,
    asked: BTreeMap<String, u64>,
    settled: BTreeSet<(String, String)>,
}

#[derive(Default)]
struct DeclarationState(Mutex<State>);

pub(crate) fn required(turn: &TurnContext) -> bool {
    !turn.session_source.is_non_root_agent()
}

fn valid_text(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && value.trim() == value
        && !value.chars().any(char::is_control)
}

pub(crate) fn submit(invocation: &ToolInvocation, declaration: TurnDeclaration) -> Result<Value, String> {
    let turn = &invocation.step_context.turn;
    let epoch = invocation.step_context.user_intent_epoch;
    if !required(turn) {
        return Err("declare_turn_scope is unavailable for this turn".into());
    }
    let invalid = |detail: &str| format!("Turn declaration rejected: {detail}. Correct and resubmit declare_turn_scope; do not ask the user to fill it in.");
    let workspace = turn.cwd_uri();
    if declaration.case_scope.iter().any(|entry| !valid_case_entry(entry, &workspace)) {
        return Err(invalid("case_scope must contain case directory IDs or absolute open-cases case directory paths"));
    }
    if declaration.affected_dependencies.iter().any(|path| !valid_text(path, 4096)
        || matches!(path.as_str(), "." | ".." | "/" | "\\"))
    {
        return Err(invalid("affected_dependencies must name specific paths, not the whole workspace or empty placeholders"));
    }
    let mut ids = BTreeSet::new();
    for decision in &declaration.unresolved_user_decisions {
        if !valid_text(&decision.id, 128) || !valid_text(&decision.question, 2048)
            || !valid_text(&decision.reason, 2048) || !ids.insert(&decision.id)
        {
            return Err(invalid("unresolved_user_decisions must have unique IDs, exact questions and specific reasons"));
        }
    }
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    let mut state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if invocation.cancellation_token.is_cancelled()
        || !invocation.session.input_queue.is_current_user_intent(epoch)
    {
        return Err(invalid("user intent changed before admission"));
    }
    if declaration.unresolved_user_decisions.iter().any(|d| state.settled.contains(&(d.id.clone(), d.question.clone()))) {
        return Err(invalid("a listed decision was already settled through request_user_input"));
    }
    if state.asked.values().any(|asking_epoch| *asking_epoch == epoch) {
        return Err(invalid("request_user_input is still waiting for a response"));
    }
    state.declaration = Some((epoch, declaration));
    Ok(serde_json::json!({"status": "recorded", "authority": "intent_only"}))
}

/// Admit the exact question list before the existing question owner can surface
/// it. Tool calls, not arbitrary model-written output, match a native handoff.
pub(crate) fn admit_questions(
    invocation: &ToolInvocation,
    questions: &[RequestUserInputQuestion],
) -> Result<QuestionAdmission, ToolFailure> {
    let turn = &invocation.step_context.turn;
    if !required(turn) {
        return Ok(QuestionAdmission(None));
    }
    let epoch = invocation.step_context.user_intent_epoch;
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    let mut state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if invocation.cancellation_token.is_cancelled() {
        return Err(ToolFailure::no_effects(
            ToolFailureCode::Cancelled,
            "User input not requested: the call was cancelled before admission.",
        ));
    }
    if !invocation.session.input_queue.is_current_user_intent(epoch) {
        return Err(ToolFailure::handler_refusal(
            ToolFailureCode::StaleInput,
            "User input not requested: the current user input changed before admission.",
            "user_intent_changed",
        ));
    }
    if state.asked.values().any(|asking_epoch| *asking_epoch == epoch) {
        return Err(ToolFailure::handler_refusal(
            ToolFailureCode::Failed,
            "User input not requested: an earlier question is already awaiting a response for the current user input.",
            "user_input_already_pending",
        ));
    }
    if !state.declaration.as_ref().is_some_and(|(revision, declaration)| {
        *revision == epoch && questions.iter().all(|question| {
            declaration.unresolved_user_decisions.iter().any(|decision| {
                decision.handoff == Handoff::RequestUserInput && decision.id == question.id
                    && decision.question == question.question
            })
        })
    }) {
        return Err(ToolFailure::handler_refusal(
            ToolFailureCode::InvalidInput,
            "User input not requested: declare each genuine unresolved user decision in declare_turn_scope with handoff=request_user_input and the same id and exact question. Resolve routine choices from available context instead.",
            "undeclared_user_decision",
        ));
    }
    state.asked.insert(invocation.call_id.clone(), epoch);
    drop(state);
    Ok(QuestionAdmission(Some((owner, invocation.call_id.clone()))))
}

pub(crate) struct QuestionAdmission(Option<(std::sync::Arc<DeclarationState>, String)>);

impl QuestionAdmission {
    pub(crate) fn settle(
        mut self,
        questions: &[RequestUserInputQuestion],
        settled: impl Fn(&str) -> bool,
    ) {
        let Some((owner, call_id)) = self.0.take() else { return; };
        let mut state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(epoch) = state.asked.remove(&call_id) else { return; };
        for question in questions.iter().filter(|question| settled(&question.id)) {
            state.settled.insert((question.id.clone(), question.question.clone()));
            if let Some((_, declaration)) = state.declaration.as_mut().filter(|(revision, _)| *revision == epoch) {
                declaration.unresolved_user_decisions.retain(|decision| decision.id != question.id);
            }
        }
    }
}

impl Drop for QuestionAdmission {
    fn drop(&mut self) {
        if let Some((owner, call_id)) = self.0.take() {
            owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).asked.remove(&call_id);
        }
    }
}

pub(crate) fn observe_case_read(turn: &TurnContext, canonical_uri: &str, requested_path: &str) {
    if !required(turn) { return; }
    let Some(path) = PathUri::parse(canonical_uri)
        .or_else(|_| turn.cwd_uri().join(requested_path)).ok() else { return; };
    if !path.ancestors().any(|path| case_open_directory(&path).is_some()) { return; }
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .cases_read.insert(path.to_string(), path);
}

fn case_open_directory(path: &PathUri) -> Option<PathUri> {
    let category = path.parent()?;
    let open_cases = category.parent()?;
    open_cases.basename()?.eq_ignore_ascii_case("open-cases")
        .then_some(())?;
    let name = category.basename()?;
    ["backend", "frontend", "mobile"].iter().any(|part| name.eq_ignore_ascii_case(part))
        .then_some(open_cases)
}

fn absolute_case_path(value: &str, workspace: &PathUri) -> Option<PathUri> {
    let path = LegacyAppPathString::from_path(Path::new(value))
        .to_path_uri(workspace.infer_path_convention()?).ok()?;
    case_open_directory(&path)?;
    Some(path)
}

fn valid_case_entry(value: &str, workspace: &PathUri) -> bool {
    if value.contains(['/', '\\']) {
        valid_text(value, 4096) && absolute_case_path(value, workspace).is_some()
    } else {
        valid_text(value, 256) && !matches!(value, "." | "..")
    }
}

struct PathComparison {
    filesystem: Option<(Arc<dyn ExecutorFileSystem>, FileSystemSandboxContext)>,
    case_insensitive: HashMap<PathUri, bool>,
}

impl PathComparison {
    fn new(turn: &TurnContext) -> Self {
        let filesystem = turn.environments.primary().map(|environment| {
            (
                environment.environment.get_filesystem(),
                codex_file_system::FileSystemSandboxContext::default(),
            )
        });
        Self { filesystem, case_insensitive: HashMap::new() }
    }

    async fn ignores_case(&mut self, directory: &PathUri) -> bool {
        if let Some(value) = self.case_insensitive.get(directory) {
            return *value;
        }
        let ignores_case = match &self.filesystem {
            Some((fs, sandbox)) => matches!(
                fs.directory_case_sensitive(directory, Some(sandbox)).await,
                Ok(Some(false))
            ),
            None => false,
        };
        self.case_insensitive.insert(directory.clone(), ignores_case);
        ignores_case
    }

    async fn key(&mut self, path: &PathUri) -> Vec<String> {
        let mut parts = Vec::new();
        let mut leaf = path.clone();
        while let Some(parent) = leaf.parent() {
            // Use URI spelling, not lossy native text: legal names can contain
            // literal separators on foreign executors or non-UTF-8 bytes.
            let component = leaf.encoded_path().trim_end_matches('/')
                .rsplit('/').next().unwrap_or_default();
            let folded = component.to_ascii_lowercase();
            // An opaque URI's last segment can encode the whole path, not
            // just this name. Case folding that payload would change identity.
            let plain_component = leaf.encoded_path().trim_end_matches('/')
                .rsplit_once('/').is_some_and(|(prefix, _)| {
                    prefix == parent.encoded_path().trim_end_matches('/')
                });
            parts.push(if plain_component && folded != component && self.ignores_case(&parent).await {
                folded
            } else {
                component.to_owned()
            });
            leaf = parent;
        }
        let mut root = leaf.as_str().trim_end_matches('/').to_owned();
        if matches!(root.as_bytes(), [b'f', b'i', b'l', b'e', b':', b'/', b'/', b'/', drive, b':']
            if drive.is_ascii_alphabetic())
        {
            // Windows drive letters identify the same namespace in either case.
            root.make_ascii_lowercase();
        }
        parts.push(root);
        parts.reverse();
        parts
    }

    async fn operation_case(
        &mut self,
        path: &PathUri,
        workspace: &[String],
    ) -> Option<(Vec<String>, PathUri)> {
        let mut inside_workspace = None;
        for case in path.ancestors() {
            let Some(open_cases) = case_open_directory(&case) else { continue; };
            let open_key = self.key(&open_cases).await;
            let case_key = self.key(&case).await;
            // The workspace may live under another case, or may itself be a
            // case root. Only an exact workspace case or a case below it counts
            // for local operations; an explicit outside path can still count.
            if case_key != workspace && workspace.starts_with(&open_key) {
                let inside = match inside_workspace {
                    Some(inside) => inside,
                    None => {
                        let inside = self.key(path).await.starts_with(workspace);
                        inside_workspace = Some(inside);
                        inside
                    }
                };
                if inside { continue; }
            }
            return Some((case_key, case));
        }
        None
    }
}

fn operation_path(cwd: &PathUri, path: &Path) -> Option<PathUri> {
    if let Some(path) = path.to_str() {
        cwd.join(path).ok()
    } else {
        PathUri::from_host_native_path(path).ok()
    }
}

impl Observations {
    pub(crate) fn observe_command(&mut self, validation: &Value) {
        let context = &validation["execution_context"];
        let Some(argv) = context["command"].as_array()
            .and_then(|args| args.iter().map(Value::as_str).collect::<Option<Vec<_>>>()) else { return; };
        if let Some(cwd) = context["cwd"].as_str() {
            self.command_dirs.insert(PathBuf::from(cwd));
        }
        let Some((program, args)) = argv.split_first() else { return; };
        let kdr = direct_kdr_qualification(program, args).or_else(|| {
            let name = Path::new(program).file_stem()?.to_str()?.to_ascii_lowercase();
            let (source, flags) = args.split_last()?;
            if !source.to_ascii_lowercase().contains("kdr") { return None; }
            let script = if matches!(name.as_str(), "powershell" | "pwsh")
                && flags.last().is_some_and(|arg| arg.eq_ignore_ascii_case("-command") || arg.eq_ignore_ascii_case("-c"))
            {
                codex_shell_command::validation::standalone_powershell_argv(source)
            } else if name == "cmd" && flags.last().is_some_and(|arg| arg.eq_ignore_ascii_case("/c")) {
                codex_shell_command::validation::standalone_argv(source)
            } else {
                None
            }?;
            let (program, args) = script.split_first()?;
            direct_kdr_qualification(program, &args.iter().map(String::as_str).collect::<Vec<_>>())
        });
        self.verification |= validation["qualification_verification"] == true || kdr == Some(false);
        self.benchmark |= validation["qualification_benchmark"] == true || kdr == Some(true);
    }
}

fn direct_kdr_qualification(program: &str, args: &[&str]) -> Option<bool> {
    if !Path::new(program).file_stem()?.to_str()?.eq_ignore_ascii_case("kdr")
        || args.iter().any(|arg| matches!(*arg, "--help" | "-h" | "--plan-only" | "--preflight-only"))
    {
        return None;
    }
    match args {
        ["benchmark", _, ..] => Some(true),
        ["verify", "list" | "map", ..] => None,
        ["verify" | "verify-fix-evidence", ..] => Some(false),
        ["managed-cargo", "run-lane", ..] if args.contains(&"--") => Some(false),
        _ => None,
    }
}

pub(crate) async fn completion_diagnostic(
    turn: &TurnContext,
    epoch: u64,
    observations: &Observations,
    changed: &BTreeSet<PathBuf>,
    final_answer: Option<&str>,
) -> Option<String> {
    if !required(turn) { return None; }
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    let (declaration, cases_read) = {
        let state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let declaration = state.declaration.as_ref()
            .filter(|(revision, _)| *revision == epoch)
            .map(|(_, declaration)| declaration.clone());
        (declaration, state.cases_read.clone())
    };
    let declaration = declaration.as_ref();
    let mut problems = Vec::new();
    if declaration.is_none() {
        problems.push("no declaration was submitted for the current user input".into());
    }
    let cwd = turn.cwd_uri();
    let mut comparison = PathComparison::new(turn);
    let workspace = comparison.key(&cwd).await;
    let paths = changed.iter().chain(&observations.command_dirs)
        .filter_map(|path| operation_path(&cwd, path));
    let mut operated_cases = BTreeMap::new();
    for path in cases_read.into_values().chain(paths) {
        if let Some((key, case)) = comparison.operation_case(&path, &workspace).await {
            operated_cases.entry(key).or_insert(case);
        }
    }

    let mut covered_cases = BTreeSet::new();
    for entry in declaration.into_iter().flat_map(|d| &d.case_scope) {
        if let Some(path) = absolute_case_path(entry, &cwd) {
            covered_cases.insert(comparison.key(&path).await);
            continue;
        }
        let mut matches = Vec::new();
        for (key, location) in &operated_cases {
            if let Some(candidate) = location.parent().and_then(|parent| parent.join(entry).ok())
                && comparison.key(&candidate).await == *key
            {
                matches.push((key, location));
            }
        }
        match matches.as_slice() {
            [(key, _)] => { covered_cases.insert((*key).clone()); }
            [] => {}
            _ => {
                let locations = matches.iter().map(|(_, location)| location.inferred_native_path_string())
                    .collect::<Vec<_>>();
                problems.push(format!(
                    "case_scope basename {entry:?} is ambiguous; use exact case directory paths {locations:?}"
                ));
            }
        }
    }
    let mut basename_counts = BTreeMap::new();
    for location in operated_cases.values() {
        if let Some(id) = location.basename() {
            *basename_counts.entry(id.to_ascii_lowercase()).or_insert(0) += 1;
        }
    }
    let mut missing_cases = Vec::new();
    for (key, location) in &operated_cases {
        if !covered_cases.contains(key) {
            let id = location.basename().unwrap_or_default();
            let same_name = basename_counts.get(&id.to_ascii_lowercase()).is_some_and(|&count| count > 1);
            missing_cases.push(if same_name { location.inferred_native_path_string() } else { id });
        }
    }
    if !missing_cases.is_empty() { problems.push(format!("case_scope omitted observed cases {missing_cases:?}")); }

    let intent = declaration.map_or(QualificationIntent::None, |d| d.qualification_intent);
    if observations.verification && !matches!(intent,
        QualificationIntent::Verification | QualificationIntent::VerificationAndBenchmark)
    {
        problems.push("qualification_intent omitted observed verification".into());
    }
    if observations.benchmark && !matches!(intent,
        QualificationIntent::Benchmark | QualificationIntent::VerificationAndBenchmark)
    {
        problems.push("qualification_intent omitted observed benchmarking".into());
    }

    let mut declared = BTreeSet::new();
    for path in declaration.into_iter().flat_map(|d| &d.affected_dependencies) {
        if let Ok(uri) = cwd.join(path) {
            declared.insert(comparison.key(&uri).await);
        }
    }
    let mut missing = Vec::new();
    for path in changed {
        if let Some(uri) = operation_path(&cwd, path)
            && declared.contains(&comparison.key(&uri).await)
        {
            continue;
        }
        missing.push(path.to_string_lossy());
    }
    if !missing.is_empty() {
        problems.push(format!("affected_dependencies omitted changed paths ({}): {:?}", missing.len(),
            missing.iter().take(64).collect::<Vec<_>>()));
    }

    if let Some(declaration) = declaration {
        for decision in &declaration.unresolved_user_decisions {
            match decision.handoff {
                Handoff::RequestUserInput => problems.push(format!(
                    "unresolved_user_decisions includes {:?} without a settled request_user_input", decision.id)),
                Handoff::Message if !final_answer.is_some_and(|answer| answer.contains(&decision.question)) =>
                    problems.push(format!("final message does not ask declared decision {:?} verbatim", decision.id)),
                Handoff::Message => {}
            }
        }
    }
    (!problems.is_empty()).then(|| format!(
        "Turn declaration check failed: {}. Correct the declaration with declare_turn_scope from the request and observed work; use explicit empty fields only when not applicable. Do not replay operations or ask the user to provide the declaration. Resolve routine decisions autonomously; ask only a genuine remaining user-owned decision. Then deliver the final answer.",
        problems.join("; ")
    ))
}

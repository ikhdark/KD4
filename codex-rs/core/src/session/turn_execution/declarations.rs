//! Model declarations are intent, not grants, receipts, or proof of coverage.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use codex_features::Feature;
use codex_protocol::protocol::SessionSource;
use codex_protocol::request_user_input::RequestUserInputQuestion;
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserDecision {
    id: String,
    question: String,
    reason: String,
    handoff: Handoff,
}

#[derive(Deserialize)]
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
    cases_read: BTreeSet<String>,
    asked: BTreeMap<String, u64>,
    settled: BTreeSet<(String, String)>,
}

#[derive(Default)]
struct DeclarationState(Mutex<State>);

pub(crate) fn required(turn: &TurnContext) -> bool {
    turn.config.features.enabled(Feature::Kd4Runtime)
        && !matches!(turn.session_source, SessionSource::Internal(_) | SessionSource::SubAgent(_))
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
    if declaration.case_scope.iter().any(|id| !valid_text(id, 256)
        || id.contains(['/', '\\']) || matches!(id.as_str(), "." | ".."))
    {
        return Err(invalid("case_scope must contain case directory IDs, not paths or empty placeholders"));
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
) -> Result<QuestionAdmission, String> {
    let turn = &invocation.step_context.turn;
    if !required(turn) { return Ok(QuestionAdmission(None)); }
    let epoch = invocation.step_context.user_intent_epoch;
    let refusal = "User input not requested: declare each genuine unresolved user decision in declare_turn_scope with handoff=request_user_input and the same id and exact question. Resolve routine choices from available context instead.";
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    let mut state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if invocation.cancellation_token.is_cancelled()
        || !invocation.session.input_queue.is_current_user_intent(epoch)
        || state.asked.values().any(|asking_epoch| *asking_epoch == epoch)
        || !state.declaration.as_ref().is_some_and(|(revision, declaration)| {
            *revision == epoch && questions.iter().all(|question| {
                declaration.unresolved_user_decisions.iter().any(|decision| {
                    decision.handoff == Handoff::RequestUserInput && decision.id == question.id
                        && decision.question == question.question
                })
            })
        })
    {
        return Err(refusal.into());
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
    let locator = codex_utils_path_uri::PathUri::parse(canonical_uri).ok();
    let path = locator.as_ref().map(|uri| uri.to_path_buf());
    let path = path.as_deref().unwrap_or_else(|| Path::new(requested_path));
    let Some(case) = operation_case(path, turn.cwd().as_path()) else { return; };
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).cases_read.insert(case);
}

fn operation_case(path: &Path, workspace: &Path) -> Option<String> {
    // A replay, child workspace, or checkout can live under another case's
    // storage. Its ancestors do not make every local operation about that case.
    let root = dependency_key(workspace, workspace);
    let path = dependency_key(workspace, path);
    let tree = format!("{}/", root.trim_end_matches('/'));
    let relative = path.strip_prefix(&tree).or_else(|| (path == root).then_some(""));
    if let Some(relative) = relative {
        return case_id(relative, false).or_else(|| case_id(&root, true));
    }
    // Operations explicitly outside the workspace may target a case by its
    // absolute path; use the closest case directory if they are nested.
    case_id(&path, false)
}

fn case_id(path: &str, require_case_root: bool) -> Option<String> {
    let parts = path.split('/').collect::<Vec<_>>();
    parts.windows(3).rev().enumerate().find_map(|(distance, parts)| {
        let ["open-cases", "backend" | "frontend", id] = parts else { return None; };
        (!id.is_empty() && (!require_case_root || distance == 0)).then(|| (*id).to_owned())
    })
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

fn dependency_key(cwd: &Path, path: &Path) -> String {
    let path = cwd.join(path);
    let mut parts = std::path::PathBuf::new();
    for component in dunce::simplified(&path).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => { parts.pop(); }
            other => parts.push(other.as_os_str()),
        }
    }
    parts.to_string_lossy().replace('\\', "/").to_ascii_lowercase()
}

pub(crate) fn completion_diagnostic(
    turn: &TurnContext,
    epoch: u64,
    observations: &Observations,
    changed: &BTreeSet<std::path::PathBuf>,
    final_answer: Option<&str>,
) -> Option<String> {
    if !required(turn) { return None; }
    let owner = turn.extension_data.get_or_init(DeclarationState::default);
    let state = owner.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let declaration = state.declaration.as_ref()
        .filter(|(revision, _)| *revision == epoch)
        .map(|(_, declaration)| declaration);
    let mut problems = Vec::new();
    if declaration.is_none() {
        problems.push("no declaration was submitted for the current user input".into());
    }
    let cwd = turn.cwd().as_path();
    let operated_cases = changed.iter().chain(&observations.command_dirs)
        .filter_map(|path| operation_case(path, cwd)).collect::<BTreeSet<_>>();
    let missing_cases = state.cases_read.iter().chain(&operated_cases).map(String::as_str)
        .filter(|case| declaration.is_none_or(|d| !d.case_scope.iter().any(|id| id.eq_ignore_ascii_case(case))))
        .collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>();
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

    let declared = declaration.into_iter().flat_map(|d| &d.affected_dependencies)
        .map(|path| dependency_key(cwd, Path::new(path))).collect::<BTreeSet<_>>();
    let missing = changed.iter().filter(|path| !declared.contains(&dependency_key(cwd, path)))
        .map(|path| path.to_string_lossy()).collect::<Vec<_>>();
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

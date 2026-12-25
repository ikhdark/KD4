//! Explicit declarations from threads of older builds. The operation is accepted
//! but no longer offered: every worker spent a request on it before patching,
//! while patches check the current source themselves.
use super::*;
use crate::agent::task_coordinator::TASK_STORE_UNAVAILABLE;
use crate::agent_communication::{AgentCommunicationContext, AgentCommunicationKind};
use codex_agent_task_store::{AssignmentId, AttemptId, EditIntentRequest, TaskActor};
use codex_protocol::ThreadId;
use codex_tools::JsonToolOutput;
use codex_tools::{JsonSchema, ToolSpec};

const TOOL: &str = "declare_edit_intents";
const REFUSAL_KIND: &str = "edit_intent_validation";
const INTENT_PATH: &str = "Repository-relative declared edit path, not authority to edit.";
const INTENT_BASE_REVISION: &str =
    "Omit for the active attempt's dispatch state, including a file that did not exist yet. Supply an exact source hash or immutable revision for another base or a path outside the dispatch scopes.";
const DECLARE_EDIT_INTENTS: &str = "Replace advisory edit intentions for an active assignment/attempt. \
    Declare exact paths and optional inclusive line regions (omit for whole file) before editing. \
    Omitted bases use that attempt’s dispatch state; explicit revisions are declarations, not verified. \
    use intents:[] to retire them. \
    Overlapping active declarations identify competing assignments and notify reachable peers. \
    Different bases have incomparable regions and warn conservatively. \
    Terminal/superseded attempts are excluded. \
    Declarations are not locks, freshness checks, scope grants or overwrite permission; \
    revalidate actual edit guards before publication.";
const INTENT_ASSIGNMENT_ID: &str =
    "A worker omits it for its own assignment; the root must name it.";
const INTENT_ATTEMPT_ID: &str = "A worker omits it for its own attempt; the root must name it.";

fn overlap_notice(assignment_id: AssignmentId, attempt_id: AttemptId, warnings: &str) -> String {
    format!(
        "Advisory edit-intent overlap with assignment {assignment_id}, attempt {attempt_id}: {warnings}. {}; reconcile current bytes before publishing.",
        codex_agent_task_store::EditIntentWarning::AUTHORITY_NOTICE,
    )
}

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL)
    }
    fn spec(&self) -> ToolSpec {
        let line = || JsonSchema {
            minimum: Some(1.into()),
            ..JsonSchema::integer(None)
        };
        let region = schema::object_schema([("start", line()), ("end", line())], &["start", "end"]);
        let intent = schema::object_schema(
            [
                ("path", JsonSchema::string(Some(INTENT_PATH.into()))),
                ("base_revision", JsonSchema::string(Some(INTENT_BASE_REVISION.into()))),
                ("region", region),
            ],
            &["path"],
        );
        schema::function_spec(
            TOOL,
            DECLARE_EDIT_INTENTS,
            schema::object_schema(
                [
                    ("assignment_id", JsonSchema::string(Some(INTENT_ASSIGNMENT_ID.into()))),
                    ("expected_attempt_id", JsonSchema::string(Some(INTENT_ATTEMPT_ID.into()))),
                    ("intents", JsonSchema { max_items: Some(128), ..JsonSchema::array(intent, None) }),
                ],
                &["intents"],
            ),
        )
    }
    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Args {
                assignment_id: Option<AssignmentId>,
                expected_attempt_id: Option<AttemptId>,
                intents: Vec<EditIntentRequest>,
            }
            let mut args: Args = parse_arguments(&function_arguments(invocation.payload.clone())?)?;
            let control = &invocation.session.services.agent_control;
            let coordinator = control.task_coordinator();
            let actor = if invocation
                .step_context
                .turn
                .session_source
                .is_non_root_agent()
            {
                let binding = coordinator
                    .binding_for_turn(&invocation.step_context.turn)
                    .filter(|b| {
                        b.thread_id.as_deref()
                            == Some(invocation.session.thread_id.to_string().as_str())
                    })
                    .ok_or_else(|| {
                        FunctionCallError::RespondToModel(
                            "edit intents require the caller's active task binding".into(),
                        )
                    })?;
                // The store still refuses ids that are not the caller's own.
                args.assignment_id.get_or_insert(binding.assignment_id);
                args.expected_attempt_id.get_or_insert(binding.attempt_id);
                TaskActor::Attempt(binding.attempt_id)
            } else {
                TaskActor::RootSession(invocation.session.thread_id.to_string())
            };
            let (Some(assignment_id), Some(attempt_id)) =
                (args.assignment_id, args.expected_attempt_id)
            else {
                return Err(argument_refusal(
                    format!(
                        "{TOOL}: the root must name the assignment_id and expected_attempt_id it declares for"
                    ),
                    REFUSAL_KIND,
                ));
            };
            let store = coordinator.store().ok_or_else(|| {
                FunctionCallError::RespondToModel(TASK_STORE_UNAVAILABLE.into())
            })?;
            let warnings = store
                .declare_edit_intent_requests(actor, assignment_id, attempt_id, args.intents)
                .await
                .map_err(|error| task::assignment_refusal(TOOL, REFUSAL_KIND, error))?;
            let author = invocation
                .step_context
                .turn
                .session_source
                .get_agent_path()
                .unwrap_or_else(AgentPath::root);
            let mut notifications = Vec::new();
            // Queue-only; no new turn or worker is started by an advisory.
            let mut recipients = std::collections::BTreeSet::new();
            let mut targets = warnings.iter().filter_map(|warning|
                warning.thread_id.clone().zip(warning.agent_path.clone())).collect::<Vec<_>>();
            // A root may declare on a worker's behalf. That worker does not see
            // this call's returned warning, so notify it as well as competitors.
            if !warnings.is_empty() {
                match coordinator.get_agent_task_binding(assignment_id).await {
                    Ok(Some(binding)) => {
                        if let Some(thread) = binding.thread_id
                            && thread != invocation.session.thread_id.to_string()
                        {
                            targets.push((thread, binding.agent_path));
                        }
                    }
                    Ok(None) => {},
                    Err(error) => notifications.push(serde_json::json!({
                        "assignment_id":assignment_id, "queued":false, "error":error.to_string()})),
                }
            }
            let advisory_text = std::sync::OnceLock::new();
            for (thread, path) in targets {
                if !recipients.insert(thread.to_string()) {
                    continue;
                }
                let result = async {
                    let thread_id = ThreadId::from_string(&thread).map_err(|e| e.to_string())?;
                    let recipient = path.parse::<AgentPath>()?;
                    control.ensure_agent_in_tree(thread_id).await.map_err(|e| e.to_string())?;
                    let text = advisory_text.get_or_init(|| {
                        let warnings = serde_json::to_string(&warnings).map_err(|e| e.to_string())?;
                        Ok::<_, String>(overlap_notice(assignment_id, attempt_id, &warnings))
                    }).clone()?;
                    let mut communication = communication_from_plaintext_message(author.clone(), recipient, text);
                    communication.trigger_turn = false;
                    control.send_inter_agent_communication(thread_id, communication,
                        AgentCommunicationContext::new(AgentCommunicationKind::Message, invocation.session.thread_id)).await.map_err(|e| e.to_string())
                }.await;
                notifications.push(serde_json::json!({"thread_id":thread, "queued":result.is_ok(), "error":result.err()}));
            }
            Ok(boxed_tool_output(JsonToolOutput::new(
                serde_json::json!({"advisory_only":true,
                "assignment_id":assignment_id, "attempt_id":attempt_id,
                "overlap_warnings":warnings, "notifications":notifications}),
            )))
        })
    }
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

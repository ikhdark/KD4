use super::*;
use crate::agent::resource_locks::AgentLockResult;
use codex_tools::JsonSchema;
use codex_tools::ToolSpec;
use std::collections::BTreeMap;
use uuid::Uuid;

const TOOL: &str = "agent_lock";
const DESCRIPTION: &str = concat!(
    "Cooperative named locks between the live agents of this root; they do not restrict ordinary writes and end with this process. ",
    "Start protected work only on status `acquired` for that resource, and keep lock.token for release. ",
    "After a lost acquire response, call acquire again. ",
    "Acquire several resources in ascending case-sensitive name order, or release what you hold first. ",
    "list is a snapshot, not proof that you hold a lock.",
);
const RECOVERY: &str = concat!(
    " recover is root-only and refuses active holders; ",
    "a finished turn alone does not end a holder.",
);
const RESOURCE: &str = "Case-sensitive name of 1..256 UTF-8 bytes, without surrounding whitespace or control characters; not a filesystem path or write permission.";
const WAIT: &str = concat!(
    "Default false: a busy lock returns at once and queues nothing. ",
    "True waits for a release until the call deadline, or 30 seconds without one; cancelled and timed_out give no ownership. ",
    "Never wait while holding a resource the owner needs.",
);
const LOCK_TOKEN: &str = concat!(
    "Per-acquisition UUID returned by acquire/list. ",
    "A stale token cannot act on a later acquisition.",
);
const INVALID_LOCK_RESOURCE: &str =
    "resource must be 1..256 UTF-8 bytes without surrounding whitespace or control characters";

pub(crate) struct Handler {
    pub(crate) worker: bool,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Args {
    Acquire {
        resource: String,
        #[serde(default)]
        wait: bool,
    },
    Release {
        resource: String,
        token: Uuid,
    },
    Recover {
        resource: String,
        token: Uuid,
    },
    List,
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL)
    }

    fn spec(&self) -> ToolSpec {
        let mut variants = Vec::new();
        for operation in ["acquire", "release", "recover", "list"] {
            if self.worker && operation == "recover" {
                continue;
            }
            let mut properties = BTreeMap::from([(
                "operation".into(),
                JsonSchema {
                    enum_values: Some(vec![JsonValue::String(operation.into())]),
                    ..JsonSchema::string(None)
                },
            )]);
            let mut required = vec!["operation".into()];
            if operation != "list" {
                properties.insert("resource".into(), JsonSchema {
                    min_length: Some(1), max_length: Some(256),
                    ..JsonSchema::string((operation == "acquire").then(|| RESOURCE.into()))
                });
                required.push("resource".into());
            }
            if matches!(operation, "release" | "recover") {
                properties.insert("token".into(), JsonSchema::string(Some(LOCK_TOKEN.into())));
                required.push("token".into());
            }
            if operation == "acquire" {
                properties.insert("wait".into(), JsonSchema::boolean(Some(WAIT.into())));
            }
            variants.push(JsonSchema::object(
                properties,
                Some(required),
                Some(false.into()),
            ));
        }
        let mut description = DESCRIPTION.to_string();
        if !self.worker {
            description.push_str(RECOVERY);
        }
        schema::function_spec(
            TOOL,
            &description,
            JsonSchema {
                one_of: Some(variants),
                ..JsonSchema::object(BTreeMap::new(), None, None)
            },
        )
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let args: Args = parse_arguments(&function_arguments(invocation.payload)?)?;
            let session = &invocation.session;
            let control = &session.services.agent_control;
            let locks = &control.registry().resource_locks;
            let validate = |resource: &str| {
                if resource.is_empty()
                    || resource.len() > 256
                    || resource.trim() != resource
                    || resource.chars().any(char::is_control)
                {
                    Err(FunctionCallError::RespondToModel(INVALID_LOCK_RESOURCE.into()))
                } else {
                    Ok(())
                }
            };
            let result = match args {
                Args::Acquire { resource, wait } => {
                    validate(&resource)?;
                    if wait {
                        // A nested deadline settles as a timed_out result, not
                        // an error that would reject sibling Code Mode promises.
                        locks
                            .acquire_wait(
                                session,
                                resource,
                                &invocation.cancellation_token,
                                crate::unified_exec::nested_poll_bound(
                                    invocation.source.nested_deadline(),
                                ),
                            )
                            .await
                    } else {
                        locks.acquire(session, resource, &invocation.cancellation_token)
                    }
                }
                Args::Release { resource, token } => {
                    validate(&resource)?;
                    locks.release(session, &resource, token)
                }
                Args::Recover { resource, token } => {
                    validate(&resource)?;
                    if session.thread_id != codex_protocol::ThreadId::from(control.session_id()) {
                        return Err(FunctionCallError::RespondToModel(
                            "only the runtime-verified root orchestrator may recover locks".into(),
                        ));
                    }
                    locks.recover(&resource, token)
                }
                Args::List => locks.list(),
            };
            Ok(boxed_tool_output(result))
        })
    }
}

impl CoreToolRuntime for Handler {
    fn delegates_workspace_admission(&self) -> bool {
        // Admitted by AgentResourceLocks, not by a workspace lease. A wait
        // must not stall this agent's other calls, including the one that
        // leads the holder to release.
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        // An interrupted waiter must observe cancellation under the owner
        // mutex instead of committing a queued acquisition later.
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        // Report the settled receipt (including a token acquired just before
        // cancellation) in the aborted response, not after it.
        true
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

// Busy, stale-token and blocked-recovery are explicit protocol states,
// not failed invocations. Code Mode must return them, not throw away
// their structured status in an exception. Invalid/unauthorized calls
// still use FunctionCallError before constructing this result.
impl_json_output!(AgentLockResult, TOOL);

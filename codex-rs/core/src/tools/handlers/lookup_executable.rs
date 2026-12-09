use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;

use codex_exec_server::LookupExecutableParams;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolFieldError;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::deliver_exact_or_retain;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) struct LookupExecutableHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    name: Option<String>,
    names: Option<Vec<String>>,
    #[serde(default)]
    all_matches: bool,
    environment_id: Option<String>,
}

fn lookup_input_failure(
    path: &str,
    expected: &str,
    correction: &str,
    message: &str,
) -> FunctionCallError {
    let mut failure =
        ToolFailure::handler_refusal(ToolFailureCode::InvalidInput, message, "lookup_arguments");
    failure.field_errors.push(ToolFieldError {
        path: path.into(),
        expected: expected.into(),
        correction: correction.into(),
    });
    FunctionCallError::structured(failure)
}

fn lookup_failure(
    code: ToolFailureCode,
    reason: &str,
    message: impl Into<String>,
) -> FunctionCallError {
    let mut failure = ToolFailure::no_effects(code, message).with_completed_execution();
    failure.details = Some(json!({"lookup_failure_reason": reason}));
    FunctionCallError::structured(failure)
}

impl ToolExecutor<ToolInvocation> for LookupExecutableHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("lookup_executable")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "lookup_executable".into(),
            description: "Resolve a literal executable name/path (`name`) or 1-32 independent names/paths (`names`, mutually exclusive) using the selected Windows execution environment's PATH and PATHEXT, without starting a shell or launching the result. Bare names search PATH directories in order, then PATHEXT suffixes in order. A PATHEXT extension is checked as-is; another dotted name (python3.12) is checked as-is first, then with each PATHEXT suffix. The current directory is searched only when a PATH entry names it (for example `.`) or the name is a path; empty PATH entries are ignored. Relative paths and PATH entries use the selected environment cwd. Missing PATHEXT defaults to .COM;.EXE;.BAT;.CMD; empty PATHEXT stays empty. Uses the executor process environment, not shell profiles, aliases, functions or command-specific env overrides. Reads go through the selected environment's filesystem; inaccessible candidates, unresolvable (for example drive-relative) PATH entries, unsupported remote peers and probe-limit failures are errors, not proof of absence. Returns the first matching regular file or found:false. Set all_matches:true with a single name for the full ordered path census and a shadowed flag. Availability at lookup time does not establish trust, launch permission, successful execution, or future availability. An oversized direct result returns an exact retained-result receipt with read_tool_output arguments instead of repeating the probes. No permission or validation policy is changed.".into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("name".into(), JsonSchema::string(Some("Single literal filename or absolute/cwd-relative path, 1-4096 UTF-8 bytes; mutually exclusive with names.".into()))),
                ("names".into(), JsonSchema { min_items: Some(1), max_items: Some(32), ..JsonSchema::array(JsonSchema::string(None), Some("1-32 literal executable names/paths. Ordered independent results, including invalid or duplicate names; mutually exclusive with name. Missing is distinct from inaccessible/unknown. At most 16384 candidate probes and 4 MiB of candidate paths per batch; exhausted lookups are unknown, not missing.".into())) }),
                ("all_matches".into(), JsonSchema::boolean(Some("With name only, return all distinct matching path strings in first-match order. Incomplete/unsupported census is an error, never an empty result. Different paths may reference the same underlying image.".into()))),
                ("environment_id".into(), JsonSchema::string(Some("Omit to use the primary execution environment; never falls back to the host.".into()))),
            ]), None, Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({
                "oneOf":[{
                "type":"object", "additionalProperties":false,
                "properties":{
                    "name":{"type":"string"}, "environment_id":{"type":"string"},
                    "matches":{"type":"array","items":{"type":"string"}}, "shadowed":{"type":"boolean"},
                    "cwd":{"type":"string"}, "found":{"type":"boolean"},
                    "path":{"type":["string","null"]}, "availability_only":{"type":"boolean","const":true}
                },
                "required":["name","environment_id","cwd","found","path","availability_only"]
                },{
                    "type":"object", "additionalProperties":false,
                    "properties":{
                        "environment_id":{"type":"string"}, "cwd":{"type":"string"},
                        "availability_only":{"const":true},
                        "results":{"type":"array","minItems":1,"maxItems":32,"items":{
                            "type":"object","additionalProperties":false,
                            "properties":{
                                "name":{"type":"string"}, "found":{"type":["boolean","null"]},
                                "path":{"type":["string","null"]}, "error":{"type":["string","null"]},
                                "status":{"enum":["found","missing","inaccessible","unsupported","invalid","unknown"]}
                            }, "required":["name","found","path","status","error"]
                        }}
                    }, "required":["environment_id","cwd","availability_only","results"]
                }]
            })).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let looked_up = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(lookup_input_failure(
                    "",
                    "a function arguments object",
                    "Supply lookup_executable function arguments.",
                    "lookup_executable requires function arguments",
                ));
            };
            let args: Arguments = parse_arguments(arguments)?;
            if args.name.is_some() == args.names.is_some() {
                return Err(lookup_input_failure(
                    "",
                    "exactly one of name and names",
                    "Provide a single name or a batch in names, not both.",
                    "provide name or names (1-32 entries), exclusively",
                ));
            }
            if args.all_matches && args.name.is_none() {
                return Err(lookup_input_failure(
                    "/all_matches",
                    "true only with the single name form",
                    "Omit all_matches for a names batch.",
                    "all_matches requires the single name form",
                ));
            }
            if args.names.as_ref().is_some_and(|names| names.is_empty() || names.len() > 32) {
                return Err(lookup_input_failure(
                    "/names",
                    "an array of 1-32 literal names or paths",
                    "Use a batch with 1-32 entries.",
                    "names must contain 1-32 entries",
                ));
            }
            if let Some(name) = &args.name {
                // The single-lookup transport erases executor error kinds. Refuse
                // caller-owned name errors here, but let the executor own PATH,
                // PATHEXT and filesystem failures. Batch items stay independent.
                if name.is_empty() || name.len() > 4096 || name.contains(['\0', '*', '?', '"']) {
                    return Err(lookup_input_failure(
                        "/name",
                        "a literal executable name or path, 1-4096 UTF-8 bytes",
                        "Supply a literal name or path without NUL, wildcards or quotes.",
                        "name must be a literal executable name or path, 1-4096 UTF-8 bytes",
                    ));
                }
                let program = Path::new(name);
                if !program.is_absolute()
                    && (program.has_root()
                        || matches!(program.components().next(), Some(Component::Prefix(_))))
                {
                    return Err(lookup_input_failure(
                        "/name",
                        "a bare name, an absolute path or a cwd-relative path",
                        "Replace the drive-relative or rooted-without-drive path.",
                        "drive-relative and rooted-without-drive executable paths are ambiguous",
                    ));
                }
            }
            let environments = &invocation.step_context.environments;
            if let Some(id) = args.environment_id.as_deref()
                && !environments.turn_environments.iter().any(|entry| entry.environment_id == id)
                && !environments.starting.iter().any(|entry| entry.selection.environment_id == id)
            {
                return Err(lookup_input_failure(
                    "/environment_id",
                    "an execution environment selected for this turn",
                    "Supply a selected environment ID or omit environment_id for the default.",
                    "lookup_executable requires an environment selected for this turn",
                ));
            }
            let environment = wait_for_tool_environment(
                environments,
                args.environment_id.as_deref(),
                &invocation.cancellation_token,
            )
            .await
            .map_err(|error| lookup_failure(
                ToolFailureCode::Failed, "environment_unavailable", error.to_string(),
            ))?
            .ok_or_else(|| lookup_failure(
                ToolFailureCode::Failed,
                "environment_unavailable",
                "lookup_executable requires a selected execution environment",
            ))?;
            if let Some(names) = args.names {
                let params = codex_exec_server::LookupExecutablesParams {
                    names: names.clone(), cwd: environment.cwd().clone(),
                    sandbox: Some(invocation.step_context.turn.file_system_sandbox_context(None, environment.cwd())),
                };
                let results = tokio::select! {
                    biased;
                    _ = invocation.cancellation_token.cancelled() => return Err(lookup_failure(
                        ToolFailureCode::Cancelled, "cancelled", "executable lookup cancelled",
                    )),
                    result = environment.environment.lookup_executables(params) => result.map_err(|error| lookup_failure(
                        ToolFailureCode::Failed, "executor_lookup_failed", error.to_string(),
                    ))?,
                };
                if results.len() != names.len() {
                    return Err(lookup_failure(
                        ToolFailureCode::Failed,
                        "batch_result_count_mismatch",
                        "executable batch result count mismatch",
                    ));
                }
                let results = names.into_iter().zip(results).map(|(name, result)| {
                    use codex_file_system::FileSystemLookupResult as R;
                    let (found, path, status, error) = match result {
                        R::Resolved { path } => (Some(true), Some(path.inferred_native_path_string()), "found", None),
                        R::Missing => (Some(false), None, "missing", None),
                        R::Inaccessible { error } => (None, None, "inaccessible", Some(error)),
                        R::Unsupported { error } => (None, None, "unsupported", Some(error)),
                        R::Invalid { error } => (None, None, "invalid", Some(error)),
                        R::Unknown { error } => (None, None, "unknown", Some(error)),
                    };
                    json!({"name":name,"found":found,"path":path,"status":status,"error":error})
                }).collect::<Vec<_>>();
                let output = JsonToolOutput::new(json!({"environment_id":environment.environment_id,
                    "cwd":environment.cwd().inferred_native_path_string(),"availability_only":true,"results":results}));
                return deliver_exact_or_retain(output, &invocation).await;
            }
            let name = args.name.expect("exclusive name validated above");
            let params = LookupExecutableParams {
                name: name.clone(),
                all_matches: args.all_matches,
                cwd: environment.cwd().clone(),
                sandbox: Some(
                    invocation
                        .step_context
                        .turn
                        .file_system_sandbox_context(None, environment.cwd()),
                ),
            };
            let response = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => return Err(lookup_failure(
                    ToolFailureCode::Cancelled, "cancelled", "executable lookup cancelled",
                )),
                result = environment.environment.lookup_executable(params) => result.map_err(|error| lookup_failure(
                    ToolFailureCode::Failed, "executor_lookup_failed", error.to_string(),
                ))?,
            };
            let mut result = json!({
                "name":name, "environment_id":environment.environment_id,
                "cwd":environment.cwd().inferred_native_path_string(), "found":response.path.is_some(),
                "path":response.path.map(|path| path.inferred_native_path_string()), "availability_only":true,
            });
            if args.all_matches {
                let paths = response.matches.ok_or_else(|| lookup_failure(
                    ToolFailureCode::Failed,
                    "all_match_census_unavailable",
                    "selected executor did not report an all-match census",
                ))?;
                result["shadowed"] = json!(paths.len() > 1);
                result["matches"] = json!(paths.into_iter().map(|path| path.inferred_native_path_string()).collect::<Vec<_>>());
            }
            let output = JsonToolOutput::new(result);
            deliver_exact_or_retain(output, &invocation).await
        };
        // Lookup probes candidate files without launching anything; a legacy
        // failure leaves no effects to recover.
        Box::pin(async move {
            looked_up
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for LookupExecutableHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

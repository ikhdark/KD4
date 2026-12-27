use std::collections::BTreeMap;
use std::future::Future;
use codex_exec_server::LookupExecutableParams;
use codex_exec_server::MAX_LOOKUP_NAME_BYTES;
use codex_exec_server::MAX_LOOKUP_NAMES;
use codex_exec_server::MAX_LOOKUP_PROBES;
use codex_exec_server::executable_lookup_name_error;
use codex_exec_server::is_ambiguous_executable_path;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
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
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::selected_environment_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const LOOKUP_EXECUTABLE_ALL_MATCHES_DESCRIPTION: &str =
    "With name only, return all distinct matching path strings in first-match order. Incomplete/unsupported census is an error, never an empty result. Different paths may reference the same underlying image.";
const SUPPLY_LOOKUP_ARGUMENTS: &str = "Supply arguments for inspect_environment/executable.";
const CORRECT_LOOKUP_FORM: &str = "Provide a single name or a batch in names, not both.";
const CORRECT_ALL_MATCHES: &str = "Omit all_matches for a names batch.";
const CORRECT_LOOKUP_NAME: &str = "Supply a literal name or path without NUL, wildcards or quotes.";
const CORRECT_AMBIGUOUS_LOOKUP_PATH: &str =
    "Replace the drive-relative or rooted-without-drive path.";

fn lookup_executable_description() -> String {
    format!(
        "Resolve a literal executable name/path (`name`) or 1-{MAX_LOOKUP_NAMES} independent names/paths (`names`, mutually exclusive) using the selected Windows execution environment's PATH and PATHEXT, without starting a shell or launching the result. \
         Bare names search PATH directories in order, then PATHEXT suffixes in order. \
         A PATHEXT extension is checked as-is; another dotted name (python3.12) is checked as-is first, then with each PATHEXT suffix. \
         The current directory is searched only when a PATH entry names it (for example `.`) or the name is a path; empty PATH entries are ignored. \
         Relative paths and PATH entries use the selected environment cwd. \
         Missing PATHEXT defaults to .COM;.EXE;.BAT;.CMD; empty PATHEXT stays empty. \
         Uses the executor process environment, not shell profiles, aliases, functions or command-specific env overrides. \
         Reads go through the selected environment's filesystem; inaccessible candidates, unresolvable (for example drive-relative) PATH entries and probe-limit failures are errors, not proof of absence. \
         Returns the first matching regular file or found:false. \
         Set all_matches:true with a single name for the full ordered path census and a shadowed flag. \
         Availability at lookup time does not establish trust, launch permission, successful execution, or future availability. \
         No permission or validation policy is changed."
    )
}

fn lookup_name_description() -> String {
    format!("Single literal filename or absolute/cwd-relative path, 1-{MAX_LOOKUP_NAME_BYTES} UTF-8 bytes; mutually exclusive with names.")
}

fn lookup_names_description() -> String {
    format!("1-{MAX_LOOKUP_NAMES} literal executable names/paths. Ordered independent results, including invalid or duplicate names; mutually exclusive with name. Missing is distinct from inaccessible/unknown. At most {MAX_LOOKUP_PROBES} candidate probes and 4 MiB of candidate paths per batch; exhausted lookups are unknown, not missing.")
}

fn correct_lookup_batch_size() -> String {
    format!("Use a batch with 1-{MAX_LOOKUP_NAMES} entries.")
}

pub(crate) struct LookupExecutableHandler;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LookupStatus {
    Found,
    Missing,
    Inaccessible,
    Unsupported,
    Invalid,
    Unknown,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LookupFailure {
    Cancelled,
    ExecutorLookupFailed,
    EnvironmentUnavailable,
    BatchResultCountMismatch,
    AllMatchCensusUnavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    name: Option<String>,
    names: Option<Vec<String>>,
    #[serde(default)]
    all_matches: bool,
}

fn lookup_input_failure(
    path: &str,
    expected: &str,
    correction: &str,
    message: &str,
) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::invalid_field_refusal(
        message,
        "lookup_arguments",
        path,
        expected,
        correction,
    ))
}

fn lookup_failure(reason: LookupFailure, message: impl Into<String>) -> FunctionCallError {
    let code = match reason {
        LookupFailure::Cancelled => ToolFailureCode::Cancelled,
        LookupFailure::ExecutorLookupFailed
        | LookupFailure::EnvironmentUnavailable
        | LookupFailure::BatchResultCountMismatch
        | LookupFailure::AllMatchCensusUnavailable => ToolFailureCode::Failed,
    };
    let mut failure = ToolFailure::no_effects(code, message).with_completed_execution();
    failure.details = Some(json!({"lookup_failure_reason": reason}));
    FunctionCallError::structured(failure)
}

async fn execute_lookup<T>(
    invocation: &ToolInvocation,
    request: impl Future<Output = Result<T, codex_exec_server::ExecServerError>>,
) -> Result<T, FunctionCallError> {
    tokio::select! {
        biased;
        _ = invocation.cancellation_token.cancelled() => Err(lookup_failure(
            LookupFailure::Cancelled, "executable lookup cancelled",
        )),
        result = request => result.map_err(|error| lookup_failure(
            LookupFailure::ExecutorLookupFailed, error.to_string(),
        )),
    }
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
            description: lookup_executable_description(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("name".into(), JsonSchema::string(Some(lookup_name_description()))),
                ("names".into(), JsonSchema { min_items: Some(1), max_items: Some(MAX_LOOKUP_NAMES as u64), ..JsonSchema::array(JsonSchema::string(None), Some(lookup_names_description())) }),
                ("all_matches".into(), JsonSchema::boolean(Some(LOOKUP_EXECUTABLE_ALL_MATCHES_DESCRIPTION.into()))),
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
                        "results":{"type":"array","minItems":1,"maxItems":MAX_LOOKUP_NAMES,"items":{
                            "type":"object","additionalProperties":false,
                            "properties":{
                                "name":{"type":"string"}, "found":{"type":["boolean","null"]},
                                "path":{"type":["string","null"]}, "error":{"type":["string","null"]},
                                "status":{"enum":[
                                    LookupStatus::Found,
                                    LookupStatus::Missing,
                                    LookupStatus::Inaccessible,
                                    LookupStatus::Unsupported,
                                    LookupStatus::Invalid,
                                    LookupStatus::Unknown,
                                ]}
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
                    SUPPLY_LOOKUP_ARGUMENTS,
                    &function_arguments_required("lookup_executable"),
                ));
            };
            let args: Arguments = parse_arguments(arguments)?;
            if args.name.is_some() == args.names.is_some() {
                return Err(lookup_input_failure(
                    "",
                    "exactly one of name and names",
                    CORRECT_LOOKUP_FORM,
                    "provide name or names (1-32 entries), exclusively",
                ));
            }
            if args.all_matches && args.name.is_none() {
                return Err(lookup_input_failure(
                    "/all_matches",
                    "true only with the single name form",
                    CORRECT_ALL_MATCHES,
                    "all_matches requires the single name form",
                ));
            }
            if args.names.as_ref().is_some_and(|names| names.is_empty() || names.len() > MAX_LOOKUP_NAMES) {
                return Err(lookup_input_failure(
                    "/names",
                    &format!("an array of 1-{MAX_LOOKUP_NAMES} literal names or paths"),
                    &correct_lookup_batch_size(),
                    &format!("names must contain 1-{MAX_LOOKUP_NAMES} entries"),
                ));
            }
            if let Some(name) = &args.name {
                // The single-lookup transport erases executor error kinds. Refuse
                // caller-owned name errors here, but let the executor own PATH,
                // PATHEXT and filesystem failures. Batch items stay independent.
                if let Some(message) = executable_lookup_name_error(name) {
                    return Err(lookup_input_failure(
                        "/name",
                        &format!("a literal executable name or path, 1-{MAX_LOOKUP_NAME_BYTES} UTF-8 bytes"),
                        CORRECT_LOOKUP_NAME,
                        &message,
                    ));
                }
                if is_ambiguous_executable_path(name) {
                    return Err(lookup_input_failure(
                        "/name",
                        "a bare name, an absolute path or a cwd-relative path",
                        CORRECT_AMBIGUOUS_LOOKUP_PATH,
                        "drive-relative and rooted-without-drive executable paths are ambiguous",
                    ));
                }
            }
            let environments = &invocation.step_context.environments;
            let environment = wait_for_tool_environment(
                environments,
                &invocation.cancellation_token,
            )
            .await
            .map_err(|error| lookup_failure(
                LookupFailure::EnvironmentUnavailable, error.to_string(),
            ))?
            .ok_or_else(|| lookup_failure(
                LookupFailure::EnvironmentUnavailable,
                selected_environment_required("lookup_executable"),
            ))?;
            if let Some(names) = args.names {
                let params = codex_exec_server::LookupExecutablesParams {
                    names: names.clone(), cwd: environment.cwd().clone(),
                };
                let results = execute_lookup(
                    &invocation,
                    environment.environment.lookup_executables(params),
                )
                .await?;
                if results.len() != names.len() {
                    return Err(lookup_failure(
                        LookupFailure::BatchResultCountMismatch,
                        "executable batch result count mismatch",
                    ));
                }
                let results = names.into_iter().zip(results).map(|(name, result)| {
                    use codex_file_system::FileSystemLookupResult as R;
                    let (found, path, status, error) = match result {
                        R::Resolved { path } => (Some(true), Some(path.inferred_native_path_string()), LookupStatus::Found, None),
                        R::Missing => (Some(false), None, LookupStatus::Missing, None),
                        R::Inaccessible { error } => (None, None, LookupStatus::Inaccessible, Some(error)),
                        R::Unsupported { error } => (None, None, LookupStatus::Unsupported, Some(error)),
                        R::Invalid { error } => (None, None, LookupStatus::Invalid, Some(error)),
                        R::Unknown { error } => (None, None, LookupStatus::Unknown, Some(error)),
                    };
                    json!({"name":name,"found":found,"path":path,"status":status,"error":error})
                }).collect::<Vec<_>>();
                let output = JsonToolOutput::new(json!({"environment_id":environment.environment_id,
                    "cwd":environment.cwd().inferred_native_path_string(),"availability_only":true,"results":results}));
                return deliver_exact_or_retain(output, &invocation).await;
            }
            let Some(name) = args.name else {
                unreachable!("exclusive name validated above");
            };
            let params = LookupExecutableParams {
                name: name.clone(),
                all_matches: args.all_matches,
                cwd: environment.cwd().clone(),
            };
            let response = execute_lookup(
                &invocation,
                environment.environment.lookup_executable(params),
            )
            .await?;
            let mut result = json!({
                "name":name, "environment_id":environment.environment_id,
                "cwd":environment.cwd().inferred_native_path_string(), "found":response.path.is_some(),
                "path":response.path.map(|path| path.inferred_native_path_string()), "availability_only":true,
            });
            if args.all_matches {
                let paths = response.matches.ok_or_else(|| lookup_failure(
                    LookupFailure::AllMatchCensusUnavailable,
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

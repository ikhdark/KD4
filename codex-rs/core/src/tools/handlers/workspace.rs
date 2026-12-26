//! Advisory WAL, isolated by KD4 home and canonical workspace endpoint.
//! No ledger operation writes source. Inverse plans must return through apply_patch.
use super::{parse_arguments, wait_for_tool_environment};
use crate::FunctionCallError;
use crate::tools::context::{ToolInvocation, ToolPayload, boxed_tool_output};
use crate::tools::registry::{CoreToolRuntime, ToolExecutor};
use crate::tools::handlers::tool_environment::MISSING_ENVIRONMENT;
use codex_apply_patch::mutation_continuity_identity;
use codex_utils_path_uri::PathUri;
use codex_tools::{JsonSchema, JsonToolOutput, ResponsesApiTool, ToolName, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
pub(crate) use ledger::Bridge;
pub(super) use ledger::read_activity;
pub(super) use ledger::record;
use inverse_plan::plan;
use ledger::activity;
use ledger::key;
use ledger::open;
use ledger::reader;

pub(crate) mod compilation;
mod inverse_plan;
mod ledger;

const WORKSPACE_DESCRIPTION: &str =
    "Advisory session claims or dry-run inverse plans for owned paths and optional turn IDs. Never writes source; use revert_owned_changes for authorized guarded publication.";
const INVERSE_PLAN_ENDPOINT_UNPROVEN: &str =
    "No inverse plan for the requested scope: selected legacy history lacks a proven workspace endpoint.";
const INVERSE_PLAN_TOO_LARGE: &str =
    "No inverse plan for the requested scope: the plan exceeds 4 MiB.";
const INVERSE_PLAN_TOO_MANY_PATHS: &str =
    "No inverse plan for the requested scope: the selection exceeds 64 owned paths.";
const INVERSE_PLAN_NO_PATHS: &str = "No owned paths matched the requested inverse-plan selection.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    paths: Option<Vec<String>>,
    turns: Option<Vec<String>>,
    claims: Option<BTreeMap<String, Value>>,
}

pub(crate) struct WorkspaceHandler;
impl CoreToolRuntime for WorkspaceHandler {}
impl ToolExecutor<ToolInvocation> for WorkspaceHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("workspace_ledger")
    }
    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool{
            name:"workspace_ledger".into(),
            description:WORKSPACE_DESCRIPTION.into(),
            strict:false,defer_loading:None,output_schema:None,
            parameters:JsonSchema::object(BTreeMap::from([
                ("paths".into(),JsonSchema::array(JsonSchema::string(None),None)),
                ("turns".into(),JsonSchema::array(JsonSchema::string(None),None)),
                ("claims".into(),JsonSchema::object(BTreeMap::new(),None,Some(true.into()))),
            ]),None,Some(false.into())),
        })
    }
    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let fail = FunctionCallError::RespondToModel;
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(fail("expected ledger arguments".into()));
            };
            let args: Request = parse_arguments(arguments)?;
            let turn = &invocation.step_context.turn;
            let env = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| fail(MISSING_ENVIRONMENT.into()))?;
            if env.environment_id != "local"
                || !turn
                    .file_system_sandbox_policy()
                    .has_full_disk_read_access()
                || !turn
                    .file_system_sandbox_policy()
                    .has_full_disk_write_access()
                || codex_sandboxing::retrieval_fixture().is_some()
                || turn.session_source.is_non_root_agent()
            {
                return Err(fail(
                    "workspace plans require an unrestricted local root".into(),
                ));
            }
            let resolve = |name: &str| {
                env.cwd()
                    .join(name)
                    .map_err(|e| fail(e.to_string()))?
                    .to_abs_path()
                    .map(|p| p.as_path().to_path_buf())
                    .map_err(|e| fail(e.to_string()))
            };
            let owner = invocation.session.thread_id.to_string();
            let sql = |e: sqlx::Error| fail(format!("workspace ledger: {e}"));
            let db = open(turn.config.codex_home.as_path()).await.map_err(sql)?;
            let mut value = json!({"conflicts":[],"plan":{}});
            if let Some(claims) = args.claims {
                if claims.len() > 64 || arguments.len() > 32768 {
                    return Err(fail("claim budget exceeded".into()));
                }
                sqlx::query("DELETE FROM claims WHERE stamp<unixepoch()-180")
                    .execute(&db)
                    .await
                    .map_err(sql)?;
                for (path, stage) in claims {
                    let p = key(&resolve(&path)?);
                    let others = activity(&db, &p, &owner).await.map_err(sql)?;
                    if !others.is_empty() {
                        value["workspace_activity"][&path] = json!(others)
                    }
                    sqlx::query("INSERT OR REPLACE INTO claims VALUES(?,?,?,unixepoch())")
                        .bind(p)
                        .bind(&owner)
                        .bind(stage.to_string())
                        .execute(&db)
                        .await
                        .map_err(sql)?;
                }
            } else {
                let fs = env.environment.get_filesystem();
                if !fs.uses_host_native_paths() {
                    return Err(fail("workspace plans require native filesystem paths".into()));
                }
                let paths = match args.paths {
                    Some(paths) => paths.into_iter().map(|path| (path, None)).collect::<Vec<_>>(),
                    None => {
                        let cwd = resolve(".")?;
                        let root = codex_git_utils::get_git_repo_root(&cwd).unwrap_or(cwd);
                        let locator = PathBuf::from(key(&root));
                        let uri = PathUri::from_host_native_path(&root).map_err(|e| fail(e.to_string()))?;
                        let root = fs.canonicalize(&uri).await.map_err(|e| fail(e.to_string()))?
                            .to_abs_path().map_err(|e| fail(e.to_string()))?;
                        let rows = sqlx::query_as::<_, (String, String, Option<String>)>(
                            "SELECT DISTINCT path,turn,endpoint FROM mutations WHERE owner=?",
                        )
                        .bind(&owner)
                        .fetch_all(&db)
                        .await
                        .map_err(sql)?;
                        let mut selected = std::collections::BTreeSet::new();
                        for (key, turn, identity) in rows {
                            if args.turns.as_ref().is_some_and(|turns| !turns.contains(&turn)) {
                                continue;
                            }
                            let Some(identity) = identity else {
                                if Path::new(&key).starts_with(&locator) {
                                    return Err(fail(INVERSE_PLAN_ENDPOINT_UNPROVEN.into()));
                                }
                                continue;
                            };
                            let uri = PathUri::parse(&identity).map_err(|e| fail(e.to_string()))?;
                            let path = uri.to_abs_path().map_err(|e| fail(e.to_string()))?;
                            if path.as_path().starts_with(root.as_path()) {
                                let name = path.as_path().to_str()
                                    .ok_or_else(|| fail("workspace endpoint is not UTF-8".into()))?;
                                selected.insert((name.to_owned(), Some(identity)));
                            }
                        }
                        selected.into_iter().collect()
                    }
                };
                if paths.len() > 64 {
                    return Err(fail(INVERSE_PLAN_TOO_MANY_PATHS.into()));
                }
                if paths.is_empty() {
                    return Err(fail(INVERSE_PLAN_NO_PATHS.into()));
                }
                let mut edits = BTreeMap::<String, Vec<Value>>::new();
                let mut conflicts = Vec::new();
                let mut visited = std::collections::BTreeSet::new();
                const MAX_INVERSE_BYTES: usize = 4 << 20;
                let too_large = || fail(INVERSE_PLAN_TOO_LARGE.into());
                let mut budget = 0usize;
                let mut charge = |entry: &Value| {
                    budget = budget.saturating_add(
                        codex_protocol::artifact::script_pages::serialized_len(entry)
                            .map_err(|e| fail(e.to_string()))?,
                    );
                    if budget > MAX_INVERSE_BYTES { Err(too_large()) } else { Ok(()) }
                };
                for (path, recorded) in paths {
                    let requested = env.cwd().join(&path).map_err(|e| fail(e.to_string()))?;
                    let identity = mutation_continuity_identity(fs.as_ref(), &requested)
                        .await.map_err(|e| fail(e.to_string()))?;
                    if recorded.as_ref().is_some_and(|expected| expected != &identity) {
                        let conflict = json!({"path":path,"reason":"workspace endpoint changed"});
                        charge(&conflict)?;
                        conflicts.push(conflict);
                        continue;
                    }
                    let endpoint = PathUri::parse(&identity).map_err(|e| fail(e.to_string()))?;
                    if !visited.insert(identity) {
                        return Err(fail("duplicate workspace endpoint".into()));
                    }
                    let absolute = requested.to_abs_path().map_err(|e| fail(e.to_string()))?;
                    if absolute.as_path().to_str().and_then(|name| env.cwd().join(name).ok()).as_ref() != Some(&requested) {
                        return Err(fail("workspace endpoint cannot be represented exactly".into()));
                    }
                    let inverse = plan(
                        &db, &owner, fs.as_ref(), &requested, &endpoint, absolute.as_path(), args.turns.as_deref(),
                    ).await;
                    match inverse {
                        Ok(row) if !row.is_null() => {
                            let edit = &row[1];
                            // Carry the exact endpoint through dry runs, drafts and publication.
                            let expected = if row[0] == "add" { Value::Null } else { edit[1].clone() };
                            let guard = json!([edit[0], expected, endpoint.as_str()]);
                            charge(edit)?;
                            charge(&guard)?;
                            edits.entry("guard".into()).or_default().push(guard);
                            edits.entry(row[0].as_str().unwrap().to_owned())
                                .or_default().push(edit.clone());
                        }
                        Ok(_) => {}
                        Err(reason) => {
                            let conflict = json!({"path":path,"reason":reason});
                            charge(&conflict)?;
                            conflicts.push(conflict);
                        }
                    }
                }
                if !conflicts.is_empty() {
                    edits.clear()
                }
                value = json!({"conflicts":conflicts,"plan":edits});
                // Include grouping, separators and the envelope in the wire limit.
                if codex_protocol::artifact::script_pages::serialized_len(&value)
                    .map_err(|e| fail(e.to_string()))? > MAX_INVERSE_BYTES
                {
                    return Err(too_large());
                }
            }
            let result = JsonToolOutput::new(value);
            crate::tools::context::ensure_exact_model_delivery(&result, &invocation)?;
            Ok(boxed_tool_output(result))
        })
    }
}

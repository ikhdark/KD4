//! The inspect_architecture tools: packages, technologies, the reach of a change, and what it does
//! to them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use codex_architecture::Architecture;
use codex_architecture::Tree;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::function_arguments_required;
use crate::tools::handlers::git_inspection::prepare_git_read;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) const SURVEY: &str = "architecture_survey";
pub(crate) const DEPENDENCY: &str = "architecture_dependency";
pub(crate) const IMPACT: &str = "architecture_impact";
pub(crate) const COMPARE: &str = "architecture_compare";

const SURVEY_DESCRIPTION: &str = concat!(
    "Every Cargo, npm and Python package of the repository and how they build on each other, from manifests, locks and sources, without a build or network. ",
    "Returns {packages:[{name,path,ecosystem,version?,library,programs?,depth,builds_on,tests_with?,used_by,reaches,reached_by,technologies,files,lines,unnamed_dependencies?}],",
    "cycles,locks:[{path,packages,several_versions:[{name,versions:[{version,required_by}]}]}],own_requirements,patches,unread,sources_complete}. ",
    "depth is the longest chain of packages below; reaches and reached_by count packages at any distance. ",
    "unnamed_dependencies are declared crates that no source of the package names: check for linking, build and feature reasons before removing one. ",
    "own_requirements bypass [workspace.dependencies]; patches are copies that stand in for published packages; unread are manifests and locks that are broken or in an unsupported form, such as yarn.lock. ",
    "Project the fields you need: 100 packages are about 80 KB.",
);
const SURVEY_WITHIN: &str = "Repository-root-relative directory that limits the packages returned.";
const DEPENDENCY_DESCRIPTION: &str = concat!(
    "What the repository does with published packages: {matches,unread}, where matches has one list per name, with one entry per ecosystem that knows it. ",
    "Each has {name,ecosystem,declared_by:[{package,manifest,kind,requirement,inherited,optional?,features?}],searched_as,used_in:[{package,references,file_count,files:[{path,references}]}],",
    "locked:[{lock,version,required_by,reached_by,way,published}],patched_by?,leaves_with_it,sources_complete}. ",
    "way is the shortest path from a package of the repository; leaves_with_it is what the lock would lose together with it; ",
    "published is license, oldest supported compiler or runtime and repository from the local package cache. ",
    "An empty used_in only says that code does not name searched_as: a Python package can be imported under another name. ",
    "An empty list means that nothing read here names it, so check unread. No network: look up newer versions and maintenance elsewhere.",
);
const DEPENDENCY_NAMES: &str = "1-16 names as published, such as tokio or @types/node.";
const IMPACT_DESCRIPTION: &str = concat!(
    "What takes in a change to each file: {files:[{path,package,used_by,tested_by?,reached_by,packages,programs,changes_with}],history_unavailable}. ",
    "used_by are the packages that build on its package, tested_by those that use it only for development, reached_by counts builds at any distance, and programs are built from it. ",
    "changes_with:{commits,partners:[{path,together}]} are the files usually committed with it, such as a schema, script or document that repeats it and that no reference shows. ",
    "It counts commits of up to 40 files, and names a partner only after 5 shared commits in 70% of them; few commits prove nothing. ",
    "Packages only: for callers of a function search for them.",
);
const IMPACT_PATHS: &str = "1-64 repository-root-relative file paths, existing or not.";
const COMPARE_DESCRIPTION: &str = concat!(
    "What a change does to the architecture: {findings:[{kind,subject,effect}],before,after,unread,base_oid,head_oid}, comparing the current files, or head, with base. ",
    "kind is cycle_closed, reaches_more, version_conflict, requirement_diverges, technology_added, versions_split, package_added, package_removed, ",
    "cycle_opened, reaches_less, technology_removed or versions_merged; those that need attention come first. ",
    "before and after count packages, edges, technologies and locked. Reads manifests and locks only.",
);
const COMPARE_BASE: &str = "Git revision to compare with; default HEAD.";
const COMPARE_HEAD: &str = "Git revision to compare instead of the current files.";
const CANCELLED: &str = "inspect_architecture was cancelled; it writes nothing";
const NO_HISTORY: &str = "history unavailable: ";

const MAX_NAMES: usize = 16;
const MAX_PATHS: usize = codex_git_utils::MAX_COUPLING_PATHS;
const DEFAULT_BASE: &str = "HEAD";
/// Sources are read for this long. What was read by then is returned, marked as incomplete.
const SOURCE_TIME: Duration = Duration::from_secs(20);
const _: () = assert!(
    MAX_PATHS == 64
        && codex_git_utils::MAX_COMMIT_FILES == 40
        && codex_git_utils::MIN_SHARED_COMMITS == 5
        && codex_git_utils::MIN_SHARE_PERCENT == 70
);

#[derive(Clone, Copy)]
pub(crate) enum ArchitectureHandler {
    Survey,
    Dependency,
    Impact,
    Compare,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SurveyArguments {
    within: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DependencyArguments {
    names: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImpactArguments {
    paths: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompareArguments {
    base: Option<String>,
    head: Option<String>,
}

fn refusal(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::RespondToModel(message.into())
}

/// Reading and parsing files blocks.
async fn blocking<T: Serialize + Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<Value, FunctionCallError> {
    let value = tokio::task::spawn_blocking(move || serde_json::to_value(work())).await;
    value.map_err(|error| refusal(error.to_string()))?.map_err(|error| refusal(error.to_string()))
}

fn count(values: &[String], most: usize, name: &str) -> Result<(), FunctionCallError> {
    if (1..=most).contains(&values.len()) { Ok(()) } else { Err(refusal(format!("{name} requires 1-{most} entries"))) }
}

impl ArchitectureHandler {
    pub(crate) const ALL: [Self; 4] = [Self::Survey, Self::Dependency, Self::Impact, Self::Compare];

    /// The name that refusals give, and the runtime's own.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Survey => ("inspect_architecture/survey", SURVEY),
            Self::Dependency => ("inspect_architecture/dependency", DEPENDENCY),
            Self::Impact => ("inspect_architecture/impact", IMPACT),
            Self::Compare => ("inspect_architecture/compare", COMPARE),
        }
    }

    async fn run(self, arguments: &str, cwd: PathBuf) -> Result<Value, FunctionCallError> {
        fn parse<T: DeserializeOwned>(arguments: &str) -> Result<T, FunctionCallError> {
            parse_arguments(arguments)
        }
        match self {
            Self::Survey => {
                let args: SurveyArguments = parse(arguments)?;
                let tree = Tree::checkout(cwd).await.map_err(refusal)?;
                blocking(move || Architecture::read(tree).survey(args.within.as_deref(), Instant::now() + SOURCE_TIME)).await
            }
            Self::Dependency => {
                let args: DependencyArguments = parse(arguments)?;
                count(&args.names, MAX_NAMES, "names")?;
                let tree = Tree::checkout(cwd).await.map_err(refusal)?;
                blocking(move || {
                    let (architecture, deadline) = (Architecture::read(tree), Instant::now() + SOURCE_TIME);
                    let matches = args.names.iter().map(|name| architecture.technology(name, deadline)).collect::<Vec<_>>();
                    json!({"matches": matches, "unread": architecture.unread()})
                })
                .await
            }
            Self::Impact => {
                let args: ImpactArguments = parse(arguments)?;
                count(&args.paths, MAX_PATHS, "paths")?;
                let paths = args.paths.iter().map(|path| codex_git_utils::relative_git_path(path));
                let paths = paths.collect::<Result<Vec<_>, _>>().map_err(refusal)?;
                let (tree, history) = tokio::join!(
                    Tree::checkout(cwd.clone()),
                    codex_git_utils::change_coupling(cwd, paths.clone()),
                );
                let tree = tree.map_err(refusal)?;
                // A repository without commits still has an architecture.
                let (history, unavailable) = match history {
                    Ok(history) => (history.into_iter().map(Some).collect(), None),
                    Err(error) => (vec![None; paths.len()], Some(format!("{NO_HISTORY}{error}"))),
                };
                blocking(move || {
                    let architecture = Architecture::read(tree);
                    let rows = paths.iter().zip(history).map(|(path, history)| {
                        let mut row = architecture.impact(path);
                        row.changes_with = history;
                        row
                    });
                    json!({"files": rows.collect::<Vec<_>>(), "history_unavailable": unavailable})
                })
                .await
            }
            Self::Compare => {
                let args: CompareArguments = parse(arguments)?;
                let base = args.base.unwrap_or_else(|| DEFAULT_BASE.to_owned());
                let head = async {
                    match args.head {
                        Some(head) => Tree::commit(cwd.clone(), head).await,
                        None => Tree::checkout(cwd.clone()).await,
                    }
                };
                let (before, after) = tokio::join!(Tree::commit(cwd.clone(), base), head);
                let (before, after) = (before.map_err(refusal)?, after.map_err(refusal)?);
                blocking(move || {
                    let (base_oid, head_oid) = (json!(before.commit_oid()), json!(after.commit_oid()));
                    let mut comparison = json!(Architecture::read(after).compare(&Architecture::read(before)));
                    comparison["base_oid"] = base_oid;
                    comparison["head_oid"] = head_oid;
                    comparison
                })
                .await
            }
        }
    }
}

impl ToolExecutor<ToolInvocation> for ArchitectureHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(self.names().1)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let text = |description: &str| JsonSchema::string(Some(description.into()));
        let texts = |description: &str, most: usize| JsonSchema {
            min_items: Some(1),
            max_items: Some(most as u64),
            ..JsonSchema::array(JsonSchema::string(None), Some(description.into()))
        };
        let (description, fields, required) = match self {
            Self::Survey => (SURVEY_DESCRIPTION, vec![("within", text(SURVEY_WITHIN))], None),
            Self::Dependency => (DEPENDENCY_DESCRIPTION, vec![("names", texts(DEPENDENCY_NAMES, MAX_NAMES))], Some("names")),
            Self::Impact => (IMPACT_DESCRIPTION, vec![("paths", texts(IMPACT_PATHS, MAX_PATHS))], Some("paths")),
            Self::Compare => (COMPARE_DESCRIPTION, vec![("base", text(COMPARE_BASE)), ("head", text(COMPARE_HEAD))], None),
        };
        ToolSpec::Function(ResponsesApiTool {
            name: self.names().1.into(),
            description: description.into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(
                fields.into_iter().map(|(name, schema)| (name.to_owned(), schema)).collect::<BTreeMap<_, _>>(),
                required.map(|name| vec![name.to_owned()]),
                Some(false.into()),
            ),
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let name = self.names().0;
        let inspected = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(refusal(function_arguments_required(name)));
            };
            let cwd = prepare_git_read(&invocation, name).await?;
            let output = tokio::select! {
                _ = invocation.cancellation_token.cancelled() => return Err(refusal(CANCELLED)),
                output = self.run(arguments, cwd) => output?,
            };
            crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(output), &invocation).await
        };
        // Reading leaves no effects.
        Box::pin(async move { inspected.await.map_err(super::read_tool_output::settled_recovery_failure) })
    }
}

impl CoreToolRuntime for ArchitectureHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

//! Turns the arguments of an operation into a query of the code graph and its answer into JSON.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use codex_code_graph::index::Index;
use codex_code_graph::index::Snapshot;
use codex_code_graph::index::index_for;
use codex_code_graph::index::relative;
use codex_code_graph::queries::Scope;
use codex_code_graph::queries::dependencies;
use codex_code_graph::queries::flow_across;
use codex_code_graph::queries::impact;
use codex_code_graph::queries::outline;
use codex_code_graph::queries::paths;
use codex_code_graph::queries::runs;
use codex_code_graph::queries::unused;
use codex_code_graph::queries::usages;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use super::Operation;
use super::arguments;
use super::changes;
use super::text_mentions;
use super::on_worker;
use crate::FunctionCallError;
use crate::tools::handlers::parse_arguments;

const MAX_SYMBOLS: usize = 32;
const MAX_CALLERS_DEPTH: u32 = 12;
const MAX_COVERAGE_BYTES: u64 = 64 * 1024 * 1024;

const SYMBOL_COUNT: &str = "symbols needs 1 to 32 names";
const OUTLINE_NEEDS_SCOPE: &str = "outline needs paths, or a query to search the whole checkout";
const IMPACT_TAKES_ONE: &str = "impact takes symbols for a planned change, or base and paths for the current one, not both";
const RUNS_NEEDS_INPUT: &str =
    "runs needs coverage (report files), or output or output_path (command output with stack traces)";

fn root_is_no_folder(root: &Path) -> String {
    format!("root is not a folder: {}", root.display())
}

pub(super) enum Question {
    Usages(arguments::Usages),
    Outline(arguments::Outline),
    Paths(arguments::Paths),
    Impact(arguments::Impact),
    Flow(arguments::Flow),
    Dependencies(arguments::Dependencies),
    Unused(arguments::Unused),
    Runs(arguments::Runs),
}

pub(super) fn parse(operation: Operation, text: &str) -> Result<Question, FunctionCallError> {
    let refuse = |message: &str| Err(super::super::argument_refusal(message, "inspect_code_arguments"));
    Ok(match operation {
        Operation::Usages => {
            let arguments: arguments::Usages = parse_arguments(text)?;
            if arguments.symbols.is_empty() || arguments.symbols.len() > MAX_SYMBOLS {
                return refuse(SYMBOL_COUNT);
            }
            Question::Usages(arguments)
        }
        Operation::Outline => {
            let arguments: arguments::Outline = parse_arguments(text)?;
            if arguments.paths.is_empty() && arguments.query.is_none() {
                return refuse(OUTLINE_NEEDS_SCOPE);
            }
            Question::Outline(arguments)
        }
        Operation::Paths => Question::Paths(parse_arguments(text)?),
        Operation::Impact => {
            let arguments: arguments::Impact = parse_arguments(text)?;
            if !arguments.symbols.is_empty() && (arguments.base.is_some() || !arguments.paths.is_empty()) {
                return refuse(IMPACT_TAKES_ONE);
            }
            Question::Impact(arguments)
        }
        Operation::Flow => Question::Flow(parse_arguments(text)?),
        Operation::Dependencies => Question::Dependencies(parse_arguments(text)?),
        Operation::Unused => Question::Unused(parse_arguments(text)?),
        Operation::Runs => {
            let arguments: arguments::Runs = parse_arguments(text)?;
            if arguments.coverage.is_empty() && arguments.output.is_none() && arguments.output_path.is_none() {
                return refuse(RUNS_NEEDS_INPUT);
            }
            Question::Runs(arguments)
        }
    })
}

/// The indexed folder and the folder that relative paths start from.
struct Place {
    cwd: PathBuf,
    root: PathBuf,
}

impl Place {
    fn new(cwd: PathBuf, root: Option<&str>) -> Result<Self, String> {
        let root = match root {
            Some(root) => {
                let root = cwd.join(root);
                if !root.is_dir() {
                    return Err(root_is_no_folder(&root));
                }
                root
            }
            None => codex_git_utils::get_git_repo_root(&cwd).unwrap_or_else(|| cwd.clone()),
        };
        // Walked paths and given paths must share one spelling of the root.
        let plain = |path: PathBuf| dunce::canonicalize(&path).unwrap_or(path);
        Ok(Self { cwd: plain(cwd), root: plain(root) })
    }

    /// A path as the model writes it, relative to the root with `/`.
    fn path(&self, written: &str) -> String {
        let from_cwd = self.cwd.join(written);
        let existing = [from_cwd, self.root.join(written)].into_iter().find_map(|path| dunce::canonicalize(path).ok());
        existing
            .and_then(|path| relative(&self.root, &path))
            .unwrap_or_else(|| written.replace('\\', "/").trim_end_matches('/').to_owned())
    }

    fn paths(&self, written: &[String]) -> Vec<String> {
        written.iter().map(|path| self.path(path)).collect()
    }

    /// A symbol name, or `file:line` with the file as a path of the checkout.
    fn symbol(&self, written: &str) -> String {
        match written.rsplit_once(':') {
            Some((file, line)) if file.contains('.') && !file.ends_with(':') && line.starts_with(|ch: char| ch.is_ascii_digit()) => {
                format!("{}:{line}", self.path(file))
            }
            _ => written.to_owned(),
        }
    }

    fn symbols(&self, written: &[String]) -> Vec<String> {
        written.iter().map(|symbol| self.symbol(symbol)).collect()
    }
}

/// Bring the index up to date and answer from it on a worker thread.
async fn ask(
    place: Place,
    question: impl FnOnce(&Index, &Arc<Snapshot>, &Place, &AtomicBool) -> Result<Value, String> + Send + 'static,
) -> Result<Value, String> {
    on_worker(move |cancelled| {
        let index = index_for(&place.root);
        let snapshot = index.refresh(cancelled).map_err(|error| error.to_string())?;
        let mut answer = question(&index, &snapshot, &place, cancelled)?;
        answer["scope"] = value(&Scope::of(&snapshot))?;
        Ok(answer)
    })
    .await?
}

fn value(answer: &impl Serialize) -> Result<Value, String> {
    serde_json::to_value(answer).map_err(|error| error.to_string())
}

pub(super) async fn answer(question: Question, cwd: PathBuf) -> Result<Value, String> {
    match question {
        Question::Usages(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |_, snapshot, place, _| {
                let symbols = place.symbols(&arguments.symbols);
                let declared_in = arguments.declared_in.as_deref().map(|path| place.path(path));
                let used_in = arguments.used_in.as_deref().map(|path| place.path(path));
                let found = usages::usages(&snapshot.graph, &usages::Request {
                    symbols: &symbols,
                    declared_in: declared_in.as_deref(),
                    used_in: used_in.as_deref(),
                    roles: &arguments.roles,
                    tests: arguments.tests,
                    callers_depth: arguments.callers_depth.map(|depth| depth.min(MAX_CALLERS_DEPTH)),
                    max_sites: arguments.max_sites,
                });
                Ok(json!({ "results": value(&found)? }))
            })
            .await
        }
        Question::Outline(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |_, snapshot, place, _| {
                let paths = place.paths(&arguments.paths);
                let request = outline::Request {
                    paths: &paths,
                    query: arguments.query.as_deref(),
                    exported_only: arguments.exported_only,
                    tests: arguments.tests,
                    limit: arguments.limit,
                };
                value(&outline::outline(snapshot, &request).map_err(|error| error.to_string())?)
            })
            .await
        }
        Question::Paths(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |_, snapshot, place, _| {
                let from = arguments.from.as_deref().map(|from| place.symbol(from));
                let to = place.symbol(&arguments.to);
                let found = paths::paths(&snapshot.graph, from.as_deref(), &to, arguments.tests);
                value(&found.map_err(|error| error.to_string())?)
            })
            .await
        }
        Question::Impact(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            if !arguments.symbols.is_empty() {
                return ask(place, move |_, snapshot, place, _| {
                    let symbols = place.symbols(&arguments.symbols);
                    let found = impact::of_symbols(&snapshot.graph, &symbols, arguments.depth);
                    value(&found.map_err(|error| error.to_string())?)
                })
                .await;
            }
            let changes = changes::since(&place.root, arguments.base, &place.paths(&arguments.paths)).await?;
            ask(place, move |index, _, _, cancelled| {
                let (_, found) = impact::of_change(index, &changes.changed, arguments.depth, cancelled)
                    .map_err(|error| error.to_string())?;
                let mut answer = value(&found)?;
                changes.describe(&mut answer);
                Ok(answer)
            })
            .await
        }
        Question::Flow(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |index, snapshot, place, cancelled| {
                let path = place.path(&arguments.path);
                let request = flow_across::Request {
                    path: &path,
                    line: arguments.line,
                    variable: arguments.variable.as_deref(),
                    direction: arguments.direction,
                    levels: arguments.levels,
                };
                let found = flow_across::trace(index, &snapshot.graph, &request, cancelled);
                value(&found.map_err(|error| error.to_string())?)
            })
            .await
        }
        Question::Dependencies(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |_, snapshot, place, _| {
                let graph = &snapshot.graph;
                let package = graph.packages.iter().any(|package| package.name == arguments.of);
                let unit = if package { arguments.of } else { place.path(&arguments.of) };
                let found = dependencies::dependencies(graph, &unit, arguments.depth);
                value(&found.map_err(|error| error.to_string())?)
            })
            .await
        }
        Question::Unused(arguments) => {
            let place = Place::new(cwd, arguments.root.as_deref())?;
            ask(place, move |_, snapshot, place, _| {
                let found = unused::unused(&snapshot.graph, &place.paths(&arguments.paths)).map_err(|error| error.to_string())?;
                let mut answer = value(&found)?;
                text_mentions::add(&place.root, &mut answer);
                Ok(answer)
            })
            .await
        }
        Question::Runs(arguments) => runs(arguments, cwd).await,
    }
}

async fn runs(arguments: arguments::Runs, cwd: PathBuf) -> Result<Value, String> {
    let place = Place::new(cwd, arguments.root.as_deref())?;
    let paths = place.paths(&arguments.paths);
    let changes = match changes::since(&place.root, arguments.base.clone(), &paths).await {
        Ok(changes) => Some(changes),
        // Without a repository there is no change, but still a report.
        Err(_) if arguments.base.is_none() => None,
        Err(error) => return Err(error),
    };
    ask(place, move |index, snapshot, place, _| {
        let mut answer = json!({});
        if !arguments.coverage.is_empty() {
            let mut reports = Vec::new();
            for path in &arguments.coverage {
                reports.extend(read_reports(&place.cwd.join(path))?);
            }
            let changed = changes.as_ref().map(|changes| &changes.changed);
            let found = runs::executed(index, &snapshot.graph, &reports, changed, &paths);
            answer["executed"] = value(&found.map_err(|error| error.to_string())?)?;
        }
        let output = match (arguments.output, arguments.output_path) {
            (Some(output), _) => Some(output),
            (None, Some(path)) => {
                let bytes = std::fs::read(place.cwd.join(&path)).map_err(|error| format!("cannot read {path}: {error}"))?;
                Some(String::from_utf8_lossy(&bytes).into_owned())
            }
            (None, None) => None,
        };
        if let Some(output) = output {
            answer["failures"] = value(&runs::failures(index, &snapshot.graph, &output))?;
        }
        if let Some(changes) = changes {
            changes.describe(&mut answer);
        }
        Ok(answer)
    })
    .await
}

/// One report, or every report of a folder such as the one Node writes its V8 coverage to.
fn read_reports(path: &Path) -> Result<Vec<Vec<u8>>, String> {
    let failed = |path: &Path, error: std::io::Error| format!("cannot read {}: {error}", path.display());
    let files = if path.is_dir() {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(path).map_err(|error| failed(path, error))? {
            let file = entry.map_err(|error| failed(path, error))?.path();
            if file.is_file() {
                files.push(file);
            }
        }
        files.sort();
        files
    } else {
        vec![path.to_path_buf()]
    };
    let mut reports = Vec::new();
    let mut total = 0;
    for file in files {
        total += std::fs::metadata(&file).map_err(|error| failed(&file, error))?.len();
        if total > MAX_COVERAGE_BYTES {
            return Err(format!("the coverage reports are larger than {} MiB together; pass fewer", MAX_COVERAGE_BYTES >> 20));
        }
        reports.push(std::fs::read(&file).map_err(|error| failed(&file, error))?);
    }
    Ok(reports)
}

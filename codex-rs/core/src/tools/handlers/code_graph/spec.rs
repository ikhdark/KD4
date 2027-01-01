//! What the model reads about the inspect_code operations.

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::json;

use super::Operation;

/// Every answer ends with the same field, so each description explains only its own part.
const SCOPE: &str = " scope says what the index covers: with complete false, or for a file outside it, a missing result is no proof of absence. Folders of vendored code are left out; pass one as root to ask about it.";

const USAGES_DESCRIPTION: &str = concat!(
    "Where symbols are declared and every place that uses them, resolved through scopes, imports, re-exports, trait and class members and written types, in the live working tree. ",
    "results has one entry per name asked. symbols holds each declaration with at (path:lines), signature, doc, members of a type, implements and implemented_by. ",
    "counts are all uses by role; used_by groups them by file as `lines role in enclosing symbol`, product code before tests, and uses_omitted counts what max_sites left out. ",
    "`through Trait::method` is a use that names the trait and can run this implementation. `(by name only)` is a use whose receiver type is unknown: check it. ",
    "same_name_uses_not_linked counts uses of the name that could not be tied to any declaration. ",
    "callers lists who reaches the direct users, from distance 2 on; callers_cut means there are more. ",
    "Of a name with many declarations, the most used ones come first, with fewer uses each and no callers; also_declared counts the uses of the others. ",
    "Code that a macro generates, and calls through reflection or strings, are not seen.",
);
const OUTLINE_DESCRIPTION: &str = concat!(
    "With paths: what files or folders declare, as `first-last declaration` lines with members below their type; use exported_only for the API of a module or package. ",
    "With query: the symbols that fit a description in plain words, ranked by the words of their names, documentation, signatures, paths and what they use. covers is the share of the query words found. ",
    "The ranking matches words, not meaning: try other words before concluding that something does not exist.",
);
const PATHS_DESCRIPTION: &str = concat!(
    "How execution reaches a symbol. With from: the shortest call path between two symbols. Without: one path from each entry point (main, exported symbols, members of external traits, and with tests the tests), nearest first. ",
    "Each step is `symbol path:line`, where the line is the call to the next step. ",
    "reachable false means the whole reachable part was walked without a hit; null means that is not certain, because a limit stopped it or a use has an unknown receiver. needs_name_only_links marks an answer that depends on uncertain links. ",
    "A path shows what can happen, not that it does.",
);
const IMPACT_DESCRIPTION: &str = concat!(
    "What a change touches. Without symbols: the working tree against base (default HEAD), staged, unstaged and untracked together, compared symbol by symbol. With symbols: what changing them would touch. ",
    "changed lists symbols with the kind of change, both declarations and the uses outside the change. ",
    "stale_uses are uses that no longer fit: the name is gone (removed), the number of arguments is not accepted (argument_count) or a struct literal lacks a new field (missing_field). Changed types, visibility and trait bounds are not checked: compile for those. ",
    "reached sums up everything above the change: packages to build, entry_points that run it, tests that reach it and changed functions that no test reaches.",
);
const FLOW_DESCRIPTION: &str = concat!(
    "Follows a value through a function and its callers and callees: backward answers where it comes from, forward what it affects. Rust, TypeScript, JavaScript and Python. ",
    "functions starts with the function of the line. steps are only the statements that matter, as `line role: source <- lines it takes values from; if: lines of its conditions`. ",
    "reached says how the value got to a later function. fields lists where a field in the slice is written (backward) or read (forward) elsewhere. ",
    "not_followed names callers and callees beyond levels or a limit. approximations names what was assumed; unsure statements are kept.",
);
const DEPENDENCIES_DESCRIPTION: &str = concat!(
    "What a file or package depends on (dependencies) and what depends on it (dependents), by distance. of is a file path, or the name of a Cargo or npm package of this checkout. ",
    "File links come from resolved uses and imports, package links from the manifests. cycle_with lists units that depend on each other in both directions.",
);
const UNUSED_DESCRIPTION: &str = concat!(
    "Declarations that nothing reaches from entry points, tests or module-level code. ",
    "unreachable: not used at all and not public. public_without_users: code outside this checkout may use them. used_only_by_tests: product code does not. ",
    "used_only_by_unreachable and uncertain are only counted. ",
    "Macros, attributes, strings and other files can use a name unseen: mentioned_in_text lists every declaration whose name stands in other text of the repository, and where. A declaration that is not in it stands nowhere else, unless text_search says that the search did not finish.",
);
const RUNS_DESCRIPTION: &str = concat!(
    "Lays what a real run recorded over the code. ",
    "coverage: report files or a folder of them (lcov, llvm-cov JSON, V8 from NODE_V8_COVERAGE, coverage.py JSON, Cobertura); executed tells which functions ran. ",
    "If files changed since base, changed sorts the changed functions into run (with their lines that did not), not_run and not_in_report. ",
    "output or output_path: text with stack traces or panics; failures gives each frame its symbol and source line. ",
    "A function that ran is not thereby correct. Reports of an older build have shifted lines: use one from the current source.",
);

const SYMBOLS: &str = "1 to 32 symbols: a name, a qualified name such as Store::open or store::Store, or path:line for the symbol around a line.";
const SYMBOL: &str = "A name, a qualified name such as Store::open, or path:line.";
const PATHS: &str = "Files or folders.";
const ROOT: &str = "Folder to index instead of the repository of the working directory, such as another checkout or a vendored package.";
const DECLARED_IN: &str = "Only symbols declared in this file or folder.";
const USED_IN: &str = "Only uses in this file or folder.";
const ROLES: &str = "Only these kinds of use; default all.";
const USAGES_TESTS: &str = "Include uses in tests; default true.";
const TESTS: &str = "Include tests; default false.";
const CALLERS_DEPTH: &str = "Levels of callers, 1 to 12; default 3. 1 lists only the direct uses.";
const MAX_SITES: &str = "Uses listed per symbol; default 60.";
const QUERY: &str = "What the wanted code does, in plain words.";
const EXPORTED_ONLY: &str = "Leave out what only its own module can use.";
const LIMIT: &str = "Rows returned; default 400 declarations or 20 matches.";
const FROM: &str = "Start of the path. Omit to start from entry points.";
const BASE: &str = "Commit, branch or tag to compare the working tree with; default HEAD.";
const PLANNED_SYMBOLS: &str = "Symbols you plan to change. Omit to examine the current change.";
const CHANGED_PATHS: &str = "Only changes in these files or folders.";
const DEPTH: &str = "Steps to follow; default 12.";
const FLOW_PATH: &str = "The file that holds the value.";
const FLOW_LINE: &str = "A line that reads or assigns the value, one-based.";
const FLOW_VARIABLE: &str = "The variable, or a field path such as self.state. Default: every variable of the line.";
const FLOW_DIRECTION: &str = "backward: where the value comes from. forward: what it affects.";
const FLOW_LEVELS: &str = "Steps into callers and callees; default 2, 0 stays in the function.";
const OF: &str = "A file path or a package name.";
const DEPENDENCY_DEPTH: &str = "Levels to return; default all.";
const COVERAGE: &str = "Coverage report files, or folders of them.";
const OUTPUT: &str = "Command output that holds stack traces.";
const OUTPUT_PATH: &str = "A file with such output.";

fn names(description: &str) -> JsonSchema {
    JsonSchema::array(JsonSchema::string(None), Some(description.into()))
}

fn text(description: &str) -> JsonSchema {
    JsonSchema::string(Some(description.into()))
}

fn flag(description: &str) -> JsonSchema {
    JsonSchema::switch(codex_tools::SwitchNeed::Scope, Some(description.into()))
}

fn count(minimum: u64, description: &str) -> JsonSchema {
    JsonSchema { minimum: Some(minimum.into()), ..JsonSchema::integer(Some(description.into())) }
}

fn one_of(values: &[&str], description: Option<&str>) -> JsonSchema {
    JsonSchema::string_enum(values.iter().map(|value| json!(value)).collect(), description.map(str::to_owned))
}

pub(super) fn create(operation: Operation) -> ToolSpec {
    let (description, required, properties): (&str, &[&str], Vec<(&str, JsonSchema)>) = match operation {
        Operation::Usages => (USAGES_DESCRIPTION, &["symbols"], vec![
            ("symbols", JsonSchema { min_items: Some(1), max_items: Some(32), ..names(SYMBOLS) }),
            ("declared_in", text(DECLARED_IN)),
            ("used_in", text(USED_IN)),
            ("roles", JsonSchema::array(
                one_of(&["call", "construct", "implement", "write", "read", "type", "import"], None),
                Some(ROLES.into()),
            )),
            ("tests", flag(USAGES_TESTS)),
            ("callers_depth", count(1, CALLERS_DEPTH)),
            ("max_sites", count(1, MAX_SITES)),
        ]),
        Operation::Outline => (OUTLINE_DESCRIPTION, &[], vec![
            ("paths", names(PATHS)),
            ("query", text(QUERY)),
            ("exported_only", flag(EXPORTED_ONLY)),
            ("tests", flag(TESTS)),
            ("limit", count(1, LIMIT)),
        ]),
        Operation::Paths => (PATHS_DESCRIPTION, &["to"], vec![
            ("to", text(SYMBOL)),
            ("from", text(FROM)),
            ("tests", flag(TESTS)),
        ]),
        Operation::Impact => (IMPACT_DESCRIPTION, &[], vec![
            ("symbols", names(PLANNED_SYMBOLS)),
            ("base", text(BASE)),
            ("paths", names(CHANGED_PATHS)),
            ("depth", count(1, DEPTH)),
        ]),
        Operation::Flow => (FLOW_DESCRIPTION, &["path", "line", "direction"], vec![
            ("path", text(FLOW_PATH)),
            ("line", count(1, FLOW_LINE)),
            ("variable", text(FLOW_VARIABLE)),
            ("direction", one_of(&["backward", "forward"], Some(FLOW_DIRECTION))),
            ("levels", count(0, FLOW_LEVELS)),
        ]),
        Operation::Dependencies => (DEPENDENCIES_DESCRIPTION, &["of"], vec![
            ("of", text(OF)),
            ("depth", count(1, DEPENDENCY_DEPTH)),
        ]),
        Operation::Unused => (UNUSED_DESCRIPTION, &[], vec![("paths", names(PATHS))]),
        Operation::Runs => (RUNS_DESCRIPTION, &[], vec![
            ("coverage", names(COVERAGE)),
            ("base", text(BASE)),
            ("paths", names(PATHS)),
            ("output", text(OUTPUT)),
            ("output_path", text(OUTPUT_PATH)),
        ]),
    };
    let properties: BTreeMap<String, JsonSchema> = properties
        .into_iter()
        .chain([("root", text(ROOT))])
        .map(|(name, schema)| (name.to_owned(), schema))
        .collect();
    let required = required.iter().map(|name| (*name).to_owned()).collect();
    ToolSpec::Function(ResponsesApiTool {
        name: operation.runtime_name().into(),
        description: format!("{description}{SCOPE}"),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(properties, Some(required), Some(false.into())),
        output_schema: Some(crate::tools::context::exact_or_retained_output_schema(output_schema(operation)).into()),
    })
}

/// Field names and shapes only; the descriptions say what they mean. Empty lists and
/// zero counts are left out of an answer.
fn output_schema(operation: Operation) -> serde_json::Value {
    let string = json!({"type":"string"});
    let strings = json!({"type":"array","items":string});
    let integer = json!({"type":"integer"});
    let boolean = json!({"type":"boolean"});
    let list = |item: serde_json::Value| json!({"type":"array","items":item});
    let object = |properties: serde_json::Value| json!({"type":"object","properties":properties});
    let uses = list(object(json!({"path":string,"test":boolean,"uses":strings})));
    let declared = json!({"symbol":string,"kind":string,"at":string,"signature":string,"doc":string,"test":boolean});
    let with = |base: &serde_json::Value, more: serde_json::Value| {
        let mut fields = base.clone();
        if let (Some(fields), serde_json::Value::Object(more)) = (fields.as_object_mut(), more) {
            fields.extend(more);
        }
        fields
    };
    let reached = object(json!({"total":integer,
        "levels":list(object(json!({"distance":integer,"units":strings,"omitted":integer})))}));
    let mut fields = match operation {
        Operation::Usages => json!({"results":list(object(json!({
            "query":string,"not_found":string,
            "symbols":list(object(with(&declared, json!({
                "implements":string,"implemented_by":strings,"implemented_by_omitted":integer,
                "members":strings,"members_omitted":integer,
                "counts":{"type":"object","additionalProperties":integer},
                "used_by":uses,"uses_omitted":integer,
                "callers":list(object(json!({"distance":integer,"callers":strings}))),"callers_cut":boolean
            })))),
            "also_declared":strings,"also_declared_omitted":integer,
            "same_name_uses_not_linked":integer,"not_linked_at":strings
        })))}),
        Operation::Outline => json!({
            "files":list(object(json!({"path":string,"module":string,"lines":integer,"symbols":strings,"omitted":integer}))),
            "matches":list(object(with(&declared, json!({"uses":integer,"covers":{"type":"number"}})))),
            "omitted":integer
        }),
        Operation::Paths => json!({
            "reachable":{"type":["boolean","null"]},
            "paths":list(object(json!({"starts_at":string,"steps":strings}))),
            "paths_omitted":integer,"visited":integer,"needs_name_only_links":boolean
        }),
        Operation::Impact => json!({
            "changed":list(object(json!({"symbol":string,"change":string,"before":string,"after":string,
                "direct_uses":integer,"used_by":uses,"uses_omitted":integer}))),
            "changed_omitted":integer,
            "stale_uses":list(object(json!({"symbol":string,"reason":string,"now":string,"sites":strings,"omitted":integer}))),
            "reached":object(json!({"symbols":integer,"files":integer,"packages":strings,
                "entry_points":strings,"entry_points_omitted":integer,"tests":strings,"tests_omitted":integer,
                "reached_by_no_test":strings,"reached_by_no_test_omitted":integer,"cut":boolean})),
            "files_not_compared":strings
        }),
        Operation::Flow => json!({
            "functions":list(object(json!({"function":string,"at":string,"reached":string,"seed":strings,"steps":strings,
                "lines_in_slice":integer,"lines_total":integer,"returned":boolean,"parameters":strings,"fields":strings,
                "may_exit_early_at":list(integer.clone()),"approximations":strings}))),
            "not_followed":strings,"not_followed_omitted":integer
        }),
        Operation::Dependencies => json!({
            "of":string,"dependencies":reached,"dependents":reached,
            "cycle_with":strings,"cycle_omitted":integer
        }),
        Operation::Unused => json!({
            "unreachable":strings,"unreachable_omitted":integer,
            "public_without_users":strings,"public_without_users_omitted":integer,
            "used_only_by_tests":strings,"used_only_by_tests_omitted":integer,
            "used_only_by_unreachable":integer,"uncertain":integer,
            "mentioned_in_text":list(object(json!({"declaration":string,"places":strings,"omitted":integer}))),
            "text_search":string
        }),
        Operation::Runs => json!({
            "executed":object(json!({"format":string,"files":integer,"functions_run":integer,"functions_not_run":integer,
                "changed":object(json!({"run":strings,"not_run":strings,"not_in_report":strings,"files_not_compared":strings})),
                "not_run":strings,"not_run_omitted":integer,"files_outside_index":integer,"skipped":strings})),
            "failures":list(object(json!({"message":string,
                "frames":list(object(json!({"at":string,"symbol":string,"code":string}))),
                "frames_omitted":integer,"frames_outside_index":integer})))
        }),
    };
    if matches!(operation, Operation::Impact | Operation::Runs) {
        fields["compared_with"] = string.clone();
        fields["changed_files"] = integer.clone();
        fields["changed_files_truncated"] = boolean.clone();
        fields["paths_without_changes"] = strings.clone();
    }
    fields["scope"] = object(json!({"files":integer,"complete":boolean,"vendored_folders_left_out":strings,
        "partly_parsed":strings,"skipped":strings,"truncated":boolean}));
    object(fields)
}

//! Owns the assignment contract that a spawn or a correction advertises.

use crate::JsonSchema;
use serde_json::json;
use std::collections::BTreeMap;

const ASSIGNMENT: &str = "The worker's complete contract. \
    Changes are checked against write_scope at handoff, but commands and external effects are not confined by it. \
    Root owns integration and acceptance.";
const SCOPE_PATH: &str = "Path in the repository of cwd. A folder includes everything below it. Select another repository with cwd.";
const ASSIGNMENT_READ_SCOPE: &str =
    "Primary inputs, not a read restriction; omitted, the whole repository. On read-only reports name files to inspect or directories to search; the host checks reads of individual files and cited source lines, not entire directories.";
const ASSIGNMENT_WRITE_SCOPE: &str =
    "Every path the worker may edit; omitted, none. It cannot expand permissions. Only throwaway files under .local/scratch/<assignment_id>/ are implicit; scope shared scratch deliverables explicitly.";
const PROHIBITED_CHANGES: &str = "Paths inside write_scope that this worker must not change.";
const DEPENDENCIES: &str = "Workers by task_name, also of this call, or assignment UUIDs that must complete first. \
    The host starts this worker after them, or reports why it did not. Never inferred from overlaps.";
const TAKES_OVER: &str = "Worker or assignment whose unfinished work this one continues, instead of restating its contract. \
    A running worker is stopped first. Omitted fields except dependencies are inherited; supplied ones replace them. \
    The host hands over its report, notes, changed and read files.";
const REVIEWS: &str = "Worker or assignment that this one judges independently once it has ended. \
    The host supplies its criteria and changed files and leaves out its report; objective only adds a focus. \
    Verdicts of several reviewers are counted per criterion.";

pub(super) fn typed_assignment_schema() -> JsonSchema {
    let scope = JsonSchema::object(BTreeMap::from([
        ("path".into(), JsonSchema::string(Some(SCOPE_PATH.into()))),
    ]), Some(vec!["path".into()]), Some(false.into()));
    let scopes = JsonSchema::array(scope, None);
    let nonempty_scopes = JsonSchema {
        min_items: Some(1),
        ..scopes.clone()
    };
    let criterion = JsonSchema::object(BTreeMap::from([
        ("id".into(), nonblank_text_schema()),
        ("text".into(), nonblank_text_schema()),
    ]), Some(vec!["id".into(), "text".into()]), Some(false.into()));
    let paths = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("paths")], None)),
        ("scopes".into(), nonempty_scopes),
    ]), Some(vec!["kind".into(), "scopes".into()]), Some(false.into()));
    JsonSchema {
        // The host completes a contract that builds on another worker's.
        any_of: Some([vec!["objective", "acceptance_criteria"], vec!["takes_over"], vec!["reviews"]].into_iter()
            .map(|fields| JsonSchema::object(
                BTreeMap::new(), Some(fields.into_iter().map(Into::into).collect()), None,
            ))
            .collect()),
        description: Some(ASSIGNMENT.into()),
        ..JsonSchema::object(BTreeMap::from([
            ("objective".into(), nonblank_text_schema()),
            ("acceptance_criteria".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(criterion, None)
            }),
            ("read_scope".into(), JsonSchema {
                description: Some(ASSIGNMENT_READ_SCOPE.into()),
                ..scopes.clone()
            }),
            ("write_scope".into(), JsonSchema { description: Some(ASSIGNMENT_WRITE_SCOPE.into()), ..scopes }),
            ("prohibited_changes".into(), JsonSchema::array(paths, Some(PROHIBITED_CHANGES.into()))),
            ("dependencies".into(), JsonSchema::array(JsonSchema::string(None), Some(DEPENDENCIES.into()))),
            ("takes_over".into(), JsonSchema::string(Some(TAKES_OVER.into()))),
            ("reviews".into(), JsonSchema::string(Some(REVIEWS.into()))),
        ]), None, Some(false.into()))
    }
}

pub(super) fn nonblank_text_schema() -> JsonSchema {
    JsonSchema {
        min_length: Some(1),
        pattern: Some(codex_protocol::nonblank_text::nonblank_text_schema_pattern()),
        ..JsonSchema::string(None)
    }
}

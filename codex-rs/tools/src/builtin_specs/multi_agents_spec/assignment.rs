//! Owns the assignment contract that a spawn or a correction advertises.

use crate::JsonSchema;
use crate::SwitchNeed;
use serde_json::json;
use std::collections::BTreeMap;

const ASSIGNMENT: &str = "The worker's complete contract. \
    Changes are checked against write_scope at handoff, but commands and external effects are not confined by it. \
    Root owns integration and acceptance.";
const SCOPE_PATH: &str = "Path in the repository of cwd. Select another repository with cwd.";
const SCOPE_RECURSIVE: &str = "Omit it: a folder, and a path that does not exist yet, includes everything below it. \
    false names only the path itself and is refused for a folder in write_scope.";
const INSPECTION_EVIDENCE: &str = "Exact owned-source obligation: inspect:<normalized repository-relative file>, \
    for example inspect:src/lib.rs; not prose, an absolute path, a directory, or a glob.";
const CORRECTION_EVIDENCE: &str = "Exact evidence string that an original criterion already requires; \
    required for source_inspection, omitted or null for report_only.";
const REPORT_ONLY_EVIDENCE: &str = "Report-only criteria do not specify a separate inspect: requirement.";
const CRITERION_EVIDENCE_POLICY: &str =
    "Omit it when the worker reports the result with its evidence (report_only). source_inspection also binds a complete current read of one owned file; reading shows what it says, never that it works.";
const STOP_CONDITION: &str = "Only when the objective and criteria do not already say when to stop.";
const ASSIGNMENT_READ_SCOPE: &str =
    "Primary inputs and overlap identity, not a read restriction. On read-only reports name files to inspect or directories to search; the host checks reads of individual files and cited source lines, not entire directories.";
const ASSIGNMENT_WRITE_SCOPE: &str =
    "Every path the worker may edit. It cannot expand permissions. Only throwaway files under .local/scratch/<assignment_id>/ are implicit; scope shared scratch deliverables explicitly.";
const PROHIBITED_CHANGES: &str = "Paths inside write_scope that this worker must not change.";
const DEPENDENCIES: &str = "Workers by task_name, also of this call, or assignment UUIDs that must complete first. \
    The host starts this worker after them, or reports why it did not. Never inferred from overlaps.";
const TAKES_OVER: &str = "Worker or assignment whose unfinished work this one continues, instead of restating its contract. \
    A running worker is stopped first. Omitted fields except dependencies are inherited; supplied ones replace them. \
    The host hands over its report, notes, changed and read files.";
const REVIEWS: &str = "Worker or assignment that this one judges independently once it has ended. \
    The host supplies its criteria and changed files and leaves out its report; objective only adds a focus. \
    Verdicts of several reviewers are counted per criterion.";

pub fn criterion_evidence_policy_schema() -> JsonSchema {
    JsonSchema {
        description: Some(CRITERION_EVIDENCE_POLICY.into()),
        ..JsonSchema::object(BTreeMap::from([
            ("kind".into(), JsonSchema::string_enum(vec![json!("report_only"), json!("source_inspection")], None)),
            ("required_evidence".into(), JsonSchema::string(Some(CORRECTION_EVIDENCE.into())).allow_null()),
        ]), Some(vec!["kind".into()]), Some(false.into()))
    }
}

fn assignment_scope_constraints() -> Vec<JsonSchema> {
    let complete = [true, false].into_iter().map(|writable| {
        let mut properties = BTreeMap::from([(
            "write_scope".into(),
            JsonSchema {
                min_items: writable.then_some(1),
                max_items: (!writable).then_some(0),
                ..JsonSchema::default()
            },
        )]);
        if !writable {
            properties.insert("read_scope".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::default()
            });
        }
        let deciding = if writable { "write_scope" } else { "read_scope" };
        let required = ["objective", "acceptance_criteria", "write_scope"].into_iter()
            .chain((!writable).then_some(deciding)).map(Into::into).collect();
        JsonSchema::object(properties, Some(required), None)
    });
    // The host completes a contract that builds on another worker's.
    let related = ["takes_over", "reviews"].into_iter()
        .map(|relation| JsonSchema::object(BTreeMap::new(), Some(vec![relation.into()]), None));
    complete.chain(related).collect()
}

pub(super) fn typed_assignment_schema() -> JsonSchema {
    let scope = JsonSchema::object(BTreeMap::from([
        ("path".into(), JsonSchema::string(Some(SCOPE_PATH.into()))),
        ("recursive".into(), JsonSchema::switch(SwitchNeed::Scope, Some(SCOPE_RECURSIVE.into()))),
    ]), Some(vec!["path".into()]), Some(false.into()));
    let scopes = JsonSchema::array(scope, None);
    let nonempty_scopes = JsonSchema {
        min_items: Some(1),
        ..scopes.clone()
    };
    let inspection = JsonSchema {
        pattern: Some(r"^inspect:[^\\]+$".into()),
        min_length: Some(8),
        ..JsonSchema::string(Some(INSPECTION_EVIDENCE.into()))
    };
    let source_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("source_inspection")], None)),
        ("required_evidence".into(), inspection),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let report_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only")], None)),
        ("required_evidence".into(), JsonSchema::null(Some(REPORT_ONLY_EVIDENCE.into()))),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let policy = JsonSchema::one_of(vec![source_policy, report_policy], Some(CRITERION_EVIDENCE_POLICY.into()));
    let criterion = JsonSchema::object(BTreeMap::from([
        ("id".into(), nonblank_text_schema()),
        ("text".into(), nonblank_text_schema()),
        ("evidence_policy".into(), policy),
    ]), Some(vec!["id".into(), "text".into()]), Some(false.into()));
    let paths = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("paths")], None)),
        ("scopes".into(), nonempty_scopes),
    ]), Some(vec!["kind".into(), "scopes".into()]), Some(false.into()));
    JsonSchema {
        any_of: Some(assignment_scope_constraints()),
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
            ("stop_condition".into(), JsonSchema { description: Some(STOP_CONDITION.into()), ..nonblank_text_schema() }),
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

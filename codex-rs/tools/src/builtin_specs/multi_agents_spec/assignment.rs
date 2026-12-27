//! Owns the assignment contract that a spawn or a correction advertises.

use crate::JsonSchema;
use serde_json::json;
use std::collections::BTreeMap;

const ASSIGNMENT: &str = "The worker's complete contract. \
    Changes are checked against write_scope at handoff, but commands and external effects are not confined by it. \
    Root owns integration and acceptance.";
const SCOPE_PATH: &str = "Path in the repository of cwd. Select another repository with cwd.";
const SCOPE_RECURSIVE: &str = "Include descendants. Default false.";
const INSPECTION_EVIDENCE: &str = "Exact owned-source obligation: inspect:<normalized repository-relative file>, \
    for example inspect:src/lib.rs; not prose, an absolute path, a directory, or a glob.";
const CORRECTION_EVIDENCE: &str = "Exact evidence string that an original criterion already requires; \
    required for source_inspection or retained validation_execution, omitted or null for report_only.";
const CORRECTION_FRESHNESS: &str = "Defaults to current, which validation_execution requires. \
    Historical evidence cannot establish current correctness.";
const EVIDENCE_POLICY_KIND: &str =
    "Explicit assurance policy for this criterion, not inferred coverage. Use validation_execution only when repeating an unchanged original criterion.";
const INSPECTION_FRESHNESS: &str = "Defaults to current; current source acquisition is rehashed.";
const REPORT_ONLY_EVIDENCE: &str = "Report-only criteria do not bind native evidence.";
const CRITERION_EVIDENCE_POLICY: &str =
    "Writable assignments must retain owned source_inspection. Full .5 does not allow new validation_execution criteria. Report observed behavior separately with evidence; acceptance is root-owned.";
const ASSIGNMENT_READ_SCOPE: &str =
    "Primary inputs and overlap identity for this assignment. Not a read restriction: the worker may read and search any other relevant, permitted file; only write_scope and prohibitions limit changes.";
const ASSIGNMENT_WRITE_SCOPE: &str =
    "Required array. Empty means read-only. Declare the entire authorized write scope for edits. Scope and deliverable determine the contract; they cannot expand permissions.";
const PROHIBITED_CHANGES: &str =
    "Typed prohibitions only, e.g. [{\"kind\":\"delete\"},{\"kind\":\"move\"}]; omit or use [] when no extra prohibition is needed. Free-text strings are not valid write contracts.";
const RELEVANT_HANDLES: &str =
    "File and symbol hints within scope supplement automatic exact file and inspection locators when space permits. They grant no authority.";
const RISK_HINTS: &str = "Concrete hazards that scopes and automatic overlap warnings cannot describe.";
const CONTRACT_CLAIMS: &str = "Unique nonblank names of shared contracts. Exact matches flag overlaps, not authority.";
const DEPENDENCIES: &str = "Prerequisite assignment UUIDs with admissible completed receipts, never inferred from overlaps.";

pub fn criterion_evidence_policy_schema() -> JsonSchema {
    JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only"), json!("source_inspection"), json!("validation_execution")], Some(EVIDENCE_POLICY_KIND.into()))),
        ("required_evidence".into(), JsonSchema::string(Some(CORRECTION_EVIDENCE.into())).allow_null()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], Some(CORRECTION_FRESHNESS.into()))),
    ]), Some(vec!["kind".into()]), Some(false.into()))
}

fn assignment_scope_constraints() -> Vec<JsonSchema> {
    [true, false].into_iter().map(|writable| {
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
        JsonSchema::object(properties, None, None)
    })
    .collect()
}

pub(super) fn typed_assignment_schema() -> JsonSchema {
    let scope = JsonSchema::object(BTreeMap::from([
        ("path".into(), JsonSchema::string(Some(SCOPE_PATH.into()))),
        ("recursive".into(), JsonSchema::boolean(Some(SCOPE_RECURSIVE.into()))),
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
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")],
            Some(INSPECTION_FRESHNESS.into()))),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let report_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only")], None)),
        ("required_evidence".into(), JsonSchema::null(Some(REPORT_ONLY_EVIDENCE.into()))),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], None)),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let policy = JsonSchema::one_of(vec![source_policy, report_policy], Some(CRITERION_EVIDENCE_POLICY.into()));
    let criterion = JsonSchema::object(BTreeMap::from([
        ("id".into(), nonblank_text_schema()),
        ("text".into(), nonblank_text_schema()),
        ("evidence_policy".into(), policy),
    ]), Some(vec!["id".into(), "text".into(), "evidence_policy".into()]), Some(false.into()));
    let paths = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("paths")], None)),
        ("scopes".into(), nonempty_scopes),
    ]), Some(vec!["kind".into(), "scopes".into()]), Some(false.into()));
    let operations = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("create"), json!("delete"), json!("move")], None)),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let strings = JsonSchema::array(JsonSchema::string(None), None);
    JsonSchema {
        one_of: Some(assignment_scope_constraints()),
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
            ("stop_condition".into(), nonblank_text_schema()),
            ("prohibited_changes".into(), JsonSchema::array(JsonSchema::one_of(vec![paths, operations], None), Some(PROHIBITED_CHANGES.into()))),
            ("risk_hints".into(), JsonSchema { description: Some(RISK_HINTS.into()), ..strings.clone() }),
            ("contract_claims".into(), JsonSchema { description: Some(CONTRACT_CLAIMS.into()), ..strings.clone() }),
            ("relevant_handles".into(), JsonSchema::array(JsonSchema::one_of(vec![
                JsonSchema::object(BTreeMap::from([
                    ("kind".into(), JsonSchema::string_enum(vec!["file".into()], None)),
                    ("path".into(), JsonSchema::string(None)),
                ]), Some(vec!["kind".into(), "path".into()]), Some(false.into())),
                JsonSchema::object(BTreeMap::from([
                    ("kind".into(), JsonSchema::string_enum(vec!["symbol".into()], None)),
                    ("path".into(), JsonSchema::string(None)),
                    ("symbol".into(), JsonSchema::string(None)),
                ]), Some(vec!["kind".into(), "path".into(), "symbol".into()]), Some(false.into())),
            ], None), Some(RELEVANT_HANDLES.into()))),
            ("dependencies".into(), JsonSchema { description: Some(DEPENDENCIES.into()), ..strings }),
        ]), Some(vec!["objective".into(), "acceptance_criteria".into(), "read_scope".into(), "write_scope".into(), "stop_condition".into()]), Some(false.into()))
    }
}

pub(super) fn nonblank_text_schema() -> JsonSchema {
    JsonSchema {
        min_length: Some(1),
        pattern: Some(codex_protocol::validation::nonblank_text_schema_pattern()),
        ..JsonSchema::string(None)
    }
}

use crate::JsonSchema;
use serde_json::json;
use std::collections::BTreeMap;

pub fn criterion_evidence_policy_schema() -> JsonSchema {
    JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only"), json!("source_inspection"), json!("validation_execution")], Some("Explicit assurance policy for this criterion, not inferred coverage.".into()))),
        ("required_evidence".into(), JsonSchema::string(Some("Exact assignment required_evidence entry supporting this criterion; required for inspection/execution, omitted or null for report_only.".into())).allow_null()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], Some("Defaults to current. Current source acquisition is rehashed. Current validation_execution requires an exact required_evidence command and a matching native input-bound receipt. Relative source operands are resolved from the assignment repository root; use an absolute operand for launches from another directory. A worker's successful native exec can attach current proof only to its own declared, active attempt. Parent exec can also attach successful native evidence to matching active attempts; unbound receipts can only establish historical execution. Use only freshness values admitted by the operation schema. Historical execution cannot establish current correctness.".into()))),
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
        if writable {
            // The owned source criterion must bind at least one declared entry.
            properties.insert("required_evidence".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::default()
            });
        } else {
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
        ("path".into(), JsonSchema::string(Some("Path relative to cwd's repository root, using forward slashes; no absolute paths, parent traversal, or dot components. Select another repository with cwd, never ../ scopes.".into()))),
        ("recursive".into(), JsonSchema::boolean(Some("False for one file; true includes a directory's descendants.".into()))),
    ]), Some(vec!["path".into(), "recursive".into()]), Some(false.into()));
    let scopes = JsonSchema::array(scope, None);
    let nonempty_scopes = JsonSchema {
        min_items: Some(1),
        ..scopes.clone()
    };
    let inspection = JsonSchema {
        pattern: Some(r"^inspect:[^\\]+$".into()),
        min_length: Some(8),
        ..JsonSchema::string(Some("Exact owned-source obligation: inspect:<normalized repository-relative file>, for example inspect:src/lib.rs. Use the identical string in assignment.required_evidence and the criterion's evidence_policy.required_evidence; not prose, an absolute path, a directory, or a glob.".into()))
    };
    let source_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("source_inspection")], None)),
        ("required_evidence".into(), inspection.clone()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")],
            Some("Defaults to current; current source acquisition is rehashed.".into()))),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let validation_command = JsonSchema {
        pattern: Some(r"^\[".into()),
        ..JsonSchema::string(Some(format!("Exact argv as a JSON array string. {} Use report_only for other checks. Resolve relative sources from the assignment repository root. Include the identical string in required_evidence.", codex_protocol::validation::NATIVE_VALIDATION_HELP)))
    };
    let validation_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("validation_execution")], None)),
        ("required_evidence".into(), validation_command.clone()),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current")], None)),
    ]), Some(vec!["kind".into(), "required_evidence".into()]), Some(false.into()));
    let report_policy = JsonSchema::object(BTreeMap::from([
        ("kind".into(), JsonSchema::string_enum(vec![json!("report_only")], None)),
        ("required_evidence".into(), JsonSchema::null(Some("Report-only criteria do not bind native evidence.".into()))),
        ("freshness".into(), JsonSchema::string_enum(vec![json!("current"), json!("historical")], None)),
    ]), Some(vec!["kind".into()]), Some(false.into()));
    let policy = JsonSchema::one_of(vec![source_policy, validation_policy, report_policy], Some(
        "Writable assignments must retain owned source_inspection. A current validation_execution criterion can additionally bind a native input-bound check, never consumer verification. Report observed behavior separately with evidence; acceptance is root-owned.".into()));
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
        description: Some("Required typed contract for every spawn. Declare the outcome, read and write scopes, nonempty assignment-specific criteria with evidence policies, required evidence, and stop condition. Writable assignments must declare owned source inspection and can specify typed path/create/delete/move prohibitions. Writable launch requires a valid bounded source manifest; the observed delta is checked at handoff. Investigation manifests cover supplied handles only. Opaque commands and external IO cannot enforce this footprint. Workers can run permitted builds, benchmarks and verification within their assignment; collect other results with report_only criteria. Native input-bound validation criteria are additive to owned source inspection. Root owns integration and acceptance. Historical evidence is never promoted to current correctness.".into()),
        ..JsonSchema::object(BTreeMap::from([
            ("objective".into(), nonblank_text_schema()),
            ("acceptance_criteria".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(criterion, None)
            }),
            ("read_scope".into(), JsonSchema {
                description: Some("Primary inputs and overlap identity for this assignment. Not a read restriction: the worker may read and search any other relevant, permitted file; only write_scope and prohibitions limit changes.".into()),
                ..scopes.clone()
            }),
            ("write_scope".into(), JsonSchema { description: Some("Required array. Empty means read-only. Declare the entire authorized write scope for edits. Scope and deliverable determine the contract; they cannot expand permissions.".into()), ..scopes }),
            ("stop_condition".into(), nonblank_text_schema()),
            ("required_evidence".into(), JsonSchema::array(JsonSchema::one_of(vec![inspection, validation_command], None), Some("Writable assignments must include owned source inspection. Each entry must bind an exact source_inspection or current validation_execution criterion; report_only does not bind entries.".into()))),
            ("prohibited_changes".into(), JsonSchema::array(JsonSchema::one_of(vec![paths, operations], None), Some("Typed prohibitions only, e.g. [{\"kind\":\"delete\"},{\"kind\":\"move\"}]; omit or use [] when no extra prohibition is needed. Free-text strings are not valid write contracts.".into()))),
            ("risk_hints".into(), strings.clone()),
            ("contract_claims".into(), strings.clone()),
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
            ], None), Some("Optional repository-relative file or symbol hints within the declared task scopes. The child receives the locators and whether their paths existed at admission. Does not grant read or write authority.".into()))),
            ("dependencies".into(), strings),
        ]), Some(vec!["objective".into(), "acceptance_criteria".into(), "read_scope".into(), "write_scope".into(), "stop_condition".into(), "required_evidence".into()]), Some(false.into()))
    }
}

pub(super) fn nonblank_text_schema() -> JsonSchema {
    JsonSchema {
        min_length: Some(1),
        pattern: Some(codex_protocol::validation::nonblank_text_schema_pattern()),
        ..JsonSchema::string(None)
    }
}

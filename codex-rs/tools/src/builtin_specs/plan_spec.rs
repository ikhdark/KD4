//! Owns the role-specific update_plan contract and plan input schemas.

use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_protocol::plan_tool::InventoryStatus;
use codex_protocol::plan_tool::INVENTORY_ID_PREFIX;
use codex_protocol::plan_tool::StepBlock;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::nonblank_text::nonblank_text_schema_pattern;
use serde_json::json;
use std::collections::BTreeMap;

mod receipts;

const PLAN_STEP_DESCRIPTION: &str = "Nonblank task step text.";
const PLAN_CONTINUES_DESCRIPTION: &str =
    "step_ids of the previous plan whose unfinished work this step carries on after a rename, split or merge. Their work closes with the steps that carry it.";
const PLAN_UNDER_DESCRIPTION: &str =
    "The row that this step is a part of: its index, or its ID from step_ids. That row then follows its sub-steps and closes with the last one.";
const PLAN_NEEDS_DESCRIPTION: &str = concat!(
    "Rows that must be completed before this step starts, by index or ID. Only for real dependencies; row order implies none. ",
    "A kept row without this field keeps what it had; [] drops it.",
);
const PLAN_ADD_DESCRIPTION: &str = concat!(
    "Add rows and keep all others: break a step down with under, or add work that you found. ",
    "An index counts the current rows first, then these. Finished parts can be added as completed.",
);
const PLAN_REASON_DESCRIPTION: &str = concat!(
    "With blocked only: what exactly is missing, such as an answer, access or an outside event (nonblank, up to 2048 bytes). ",
    "Shown to the user. Any later status lifts the block.",
);
const PLAN_STEP_ID_DESCRIPTION: &str =
    "Full ID from step_ids or a unique prefix of at least eight characters.";
const PLAN_UPDATES_DESCRIPTION: &str =
    "Change statuses and keep all rows. Name each step once, by index (from 0) or step_id.";
/// Shown with every rejected update_plan call, so that closing a plan needs no lookup.
pub const PLAN_CLOSING_EXAMPLE: &str =
    r#"To close a plan send {"set":[{"step_id":"<id from step_ids>","status":"completed"}]}."#;
const PLAN_INVENTORY_ID_DESCRIPTION: &str =
    "Exact case-sensitive inventory ID (1–128 UTF-8 bytes, no whitespace, controls or brackets).";
const PLAN_INVENTORY_DESCRIPTION: &str = concat!(
    "For work with a fixed set of items: register the IDs that must be covered, then record evidence for each. ",
    "Neither completed steps nor blocked, unverified or not_applicable close an ID.",
);
const PLAN_REQUIRED_OUTCOME_DESCRIPTION: &str =
    "Required outcome for this ID (nonblank, up to 2048 bytes).";
const PLAN_REQUIRED_DESCRIPTION: &str =
    "IDs to add; earlier ones stay. An ID cannot start with inventory: or host-delegation-.";
const PLAN_DISPOSITION_ID_DESCRIPTION: &str = "The ID, plain or with its inventory: prefix.";
const PLAN_DISPOSITION_EVIDENCE_DESCRIPTION: &str =
    "Evidence reference or concrete rationale (nonblank, up to 2048 bytes). Behavior needs an observed run: compiling, checks and tests do not verify it.";
const PLAN_PLAN_DESCRIPTION: &str = concat!(
    "Create or replace the checklist with distinct step texts. ",
    "Give each part that can be finished and checked on its own its own row, under its phase, instead of one row for all of it. ",
    "An unfinished step that a replacement leaves out stays at the end. ",
    "A narrower implementation or verification subset is not a smaller authorized scope.",
);
const PLAN_WITHDRAWAL: &str = "A step that the user no longer wants goes into withdrawn instead.";
const PLAN_EXPLANATION_DESCRIPTION: &str = "Note shown with the checklist.";
const PLAN_WITHDRAWN_DESCRIPTION: &str = concat!(
    "Work that the user no longer wants: it leaves the checklist without counting as done, and a worker on it is stopped. ",
    "A message of the user must have come after the work was added; it is shown with the checklist. If the user has not said it, ask first.",
);
const PLAN_WITHDRAWN_IDS_DESCRIPTION: &str =
    "IDs from step_ids, or open requirement or inventory IDs that no step carries.";
const PLAN_USER_WORDS_DESCRIPTION: &str =
    "Only when an earlier message than the last one withdrew it: whole sentences of it, copied exactly.";
const UPDATE_PLAN_DESCRIPTION: &str = concat!(
    "Keep the checklist for work with several steps.\n",
    r#"Create: {"plan":[{"step":"...","status":"in_progress"},{"step":"...","status":"pending"}]}. The result has step_ids."#, "\n",
    r#"Change: {"set":[{"step_id":"<id>","status":"completed"},{"step_id":"<id>","status":"in_progress"}]}."#, "\n",
    r#"Break down or extend: {"add":[{"step":"...","under":"<id>"}]}."#, "\n",
    r#"Cannot go on: set the step to {"step_id":"<id>","status":"blocked","reason":"<what is missing>"} and continue with a row in step_states.ready. "#,
    "When nothing is ready, answer and report the blockers.\n",
    "Close: set the last steps completed; the plan is closed when unresolved in the result is empty.\n",
    "In Code Mode await advance_plan_step(completedIndex,nextIndex) completes one step and starts the next.\n",
    "Statuses are your own reports, not proof that the work is correct.",
);

const DISPOSITIONS: &str = concat!(
    "One row per ID: verified for a completed outcome, no_defect only after examining the item and finding none. ",
    "A host-delegation- ID is a task handed to a worker; it closes by itself.",
);
pub const UPDATE_PLAN_TOOL_NAME: &str = "update_plan";

pub fn create_update_plan_tool_for_role(is_worker: bool) -> ToolSpec {
    let status = || JsonSchema::string_enum(StepStatus::ALL.iter().map(|s| json!(s)).collect(), None);
    let nonblank_text = |description: &str| JsonSchema {
        pattern: Some(nonblank_text_schema_pattern()),
        ..JsonSchema::string(Some(description.into()))
    };
    // JSON Schema measures characters. The native plan store separately
    // enforces the UTF-8 byte limits stated in the field descriptions.
    let bounded_text = |description: &str, max_length| JsonSchema {
        max_length: Some(max_length),
        ..nonblank_text(description)
    };
    let index = JsonSchema { minimum: Some(0.into()), maximum: Some(usize::MAX.into()), ..JsonSchema::integer(None) };
    let row_reference = |description: Option<&str>| {
        JsonSchema::any_of(vec![index.clone(), JsonSchema::string(None)], description.map(str::to_owned))
    };
    let needed_rows = || JsonSchema::array(row_reference(None), Some(PLAN_NEEDS_DESCRIPTION.into())).allow_null();
    let item = JsonSchema::object(BTreeMap::from([
        ("step".into(), nonblank_text(PLAN_STEP_DESCRIPTION)),
        ("status".into(), status()),
        ("continues".into(), JsonSchema::array(JsonSchema::string(None),
            Some(PLAN_CONTINUES_DESCRIPTION.into()))),
        ("under".into(), row_reference(Some(PLAN_UNDER_DESCRIPTION)).allow_null()),
        ("needs".into(), needed_rows()),
    ]), Some(vec!["step".into(), "status".into()]), Some(false.into()));
    let added = JsonSchema {
        min_items: Some(1),
        ..JsonSchema::array(JsonSchema::object(BTreeMap::from([
            ("step".into(), nonblank_text(PLAN_STEP_DESCRIPTION)),
            ("status".into(), status()),
            ("under".into(), row_reference(Some(PLAN_UNDER_DESCRIPTION)).allow_null()),
            ("needs".into(), needed_rows()),
        ]), Some(vec!["step".into()]), Some(false.into())), Some(PLAN_ADD_DESCRIPTION.into()))
    };
    let required_value = |key: &str, shape| {
        JsonSchema::object(
            BTreeMap::from([(key.into(), shape)]),
            Some(vec![key.into()]),
            None,
        )
    };
    let array = || JsonSchema::array(JsonSchema::default(), None);
    let nonempty_array = || JsonSchema { min_items: Some(1), ..array() };
    let step_id = JsonSchema::string(Some(PLAN_STEP_ID_DESCRIPTION.into()));
    let updates = JsonSchema {
        min_items: Some(1),
        ..JsonSchema::array(JsonSchema {
            one_of: Some(vec![
                required_value("index", index.clone()),
                JsonSchema::any_of(vec![
                    required_value("step_id", JsonSchema::string(None)),
                    required_value("id", JsonSchema::string(None)),
                ], None),
            ]),
            ..JsonSchema::object(BTreeMap::from([
                ("index".into(), index.clone().allow_null()),
                ("step_id".into(), step_id.allow_null()),
                ("id".into(), JsonSchema::string(None).allow_null()),
                ("status".into(), JsonSchema::string_enum(StepStatus::ALL.iter().map(|status| json!(status))
                    .chain([json!(StepBlock::Blocked)]).collect(), None)),
                ("reason".into(), JsonSchema::string(Some(PLAN_REASON_DESCRIPTION.into())).allow_null()),
            ]), Some(vec!["status".into()]), Some(false.into()))
        }, Some(PLAN_UPDATES_DESCRIPTION.into()))
    };
    let inventory_id = || JsonSchema {
        min_length: Some(1),
        max_length: Some(128),
        pattern: Some(r"^[^\u0000-\u0020\u007F-\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000\[\]]+$".into()),
        ..JsonSchema::string(Some(PLAN_INVENTORY_ID_DESCRIPTION.into()))
    };
    let inventory = JsonSchema {
        description: Some(PLAN_INVENTORY_DESCRIPTION.into()),
        any_of: Some(vec![
            required_value("required", nonempty_array()),
            required_value("dispositions", nonempty_array()),
        ]),
        ..JsonSchema::object(BTreeMap::from([
            ("required".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
                ("id".into(), inventory_id()),
                ("requirement".into(), bounded_text(PLAN_REQUIRED_OUTCOME_DESCRIPTION, 2048)),
            ]), Some(vec!["id".into(), "requirement".into()]), Some(false.into())), Some(PLAN_REQUIRED_DESCRIPTION.into()))),
            ("dispositions".into(), JsonSchema::array(JsonSchema::object(BTreeMap::from([
                ("id".into(), JsonSchema {
                    max_length: Some(128 + INVENTORY_ID_PREFIX.len() as u64),
                    description: Some(PLAN_DISPOSITION_ID_DESCRIPTION.into()),
                    ..inventory_id()
                }),
                ("status".into(), JsonSchema::string_enum(InventoryStatus::ALL.iter().map(|status| json!(status)).collect(), None)),
                ("evidence".into(), bounded_text(PLAN_DISPOSITION_EVIDENCE_DESCRIPTION, 2048)),
            ]), Some(vec!["id".into(), "status".into(), "evidence".into()]), Some(false.into())), Some(DISPOSITIONS.into()))),
        ]), None, Some(false.into()))
    };
    let plan_description = if is_worker {
        PLAN_PLAN_DESCRIPTION.to_owned()
    } else {
        format!("{PLAN_PLAN_DESCRIPTION} {PLAN_WITHDRAWAL}")
    };
    let mut properties = BTreeMap::from([
        ("plan".into(), JsonSchema::array(item, Some(plan_description)).allow_null()),
        ("add".into(), added.allow_null()),
        ("set".into(), updates.allow_null()),
        ("inventory".into(), inventory.allow_null()),
        ("explanation".into(), JsonSchema::string(Some(
            PLAN_EXPLANATION_DESCRIPTION.into())).allow_null()),
    ]);
    let mut changes = vec![
        required_value("plan", array()),
        required_value("add", array()),
        required_value("set", array()),
        required_value("inventory", JsonSchema::object(BTreeMap::new(), None, Some(true.into()))),
        required_value("explanation", JsonSchema::string(None)),
    ];
    if !is_worker {
        // A worker's task comes from its parent, so only the root has a user to quote.
        properties.insert("withdrawn".into(), JsonSchema {
            description: Some(PLAN_WITHDRAWN_DESCRIPTION.into()),
            ..JsonSchema::object(BTreeMap::from([
                ("step_ids".into(), JsonSchema {
                    min_items: Some(1),
                    ..JsonSchema::array(JsonSchema::string(None), Some(PLAN_WITHDRAWN_IDS_DESCRIPTION.into()))
                }),
                ("user_words".into(), nonblank_text(PLAN_USER_WORDS_DESCRIPTION)),
            ]), Some(vec!["step_ids".into()]), Some(false.into()))
        }.allow_null());
        changes.push(required_value("withdrawn", JsonSchema::object(BTreeMap::new(), None, Some(true.into()))));
    }
    ToolSpec::Function(ResponsesApiTool {
        name: UPDATE_PLAN_TOOL_NAME.into(),
        description: UPDATE_PLAN_DESCRIPTION.into(),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            any_of: Some(changes),
            ..JsonSchema::object(properties, None, Some(false.into()))
        },
        output_schema: Some(receipts::update_plan_output_schema().into()),
    })
}

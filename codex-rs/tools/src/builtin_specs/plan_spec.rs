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
const PLAN_CONTINUES_DESCRIPTION: &str = concat!(
    "Exact step_ids of the previous plan whose unfinished work this step carries on after a rename, split or merge, ",
    "or open requirement IDs whose next_operation is plan.continues.",
);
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
    "Change statuses and keep all rows. Name each step once, by index (from 0) or step_id (id means the same). Afterwards at most one step may be in_progress.";
/// Shown with every rejected update_plan call, so that closing a plan needs no lookup.
pub const PLAN_CLOSING_EXAMPLE: &str = concat!(
    r#"To close a plan send {"expected_revision":"<revision>","set":[{"step_id":"<id from step_ids>","status":"completed"}]}. "#,
    "Send inventory in a call of its own.",
);
const PLAN_INVENTORY_ID_DESCRIPTION: &str =
    "Exact case-sensitive inventory ID (1–128 UTF-8 bytes, no whitespace, controls or brackets).";
const PLAN_INVENTORY_DESCRIPTION: &str = concat!(
    "For work with a fixed set of items: register the IDs that must be covered, then record evidence for each. Not together with resolve. ",
    "Neither completed steps nor blocked, unverified or not_applicable close an ID.",
);
pub const PROPOSAL_HANDOFF: &str = concat!(
    "\nWhen the user adopts your previous proposal, register its items before work or delegation via inventory.proposal. ",
    "For other formats use inventory.required. Keep every user restriction; a citation grants no authority.",
);
const PROPOSAL_GROUP: &str =
    "Unique exact fragment of one top-level Markdown list item or table body row in your previous final answer. Imports that entire group.";
const PROPOSAL_SELECTION: &str =
    "For partial adoption, include only these distinct one-based item positions (exclude the header). Omit for the whole group.";
const PROPOSAL_QUOTE: &str =
    "Quote whole sentences of the latest user message this turn that adopt the proposal, including any limits. Send separately from withdrawn.";
const PLAN_REQUIRED_OUTCOME_DESCRIPTION: &str =
    "Required outcome for this ID (nonblank, up to 2048 bytes).";
const PLAN_REQUIRED_DESCRIPTION: &str =
    "IDs to add; earlier ones stay. An ID cannot start with inventory: or host-delegation-.";
const PLAN_DISPOSITION_ID_DESCRIPTION: &str = "The ID, plain or with its inventory: prefix.";
const PLAN_DISPOSITION_EVIDENCE_DESCRIPTION: &str =
    "Evidence reference or concrete rationale (nonblank, up to 2048 bytes). Behavior needs an observed run: compiling, checks and tests do not verify it.";
const PLAN_PLAN_DESCRIPTION: &str = concat!(
    "Create or replace the checklist: distinct step texts, at most one in_progress. ",
    "Give each part that can be finished and checked on its own its own row, under its phase, instead of one row for all of it. ",
    "A replacement must carry each unfinished step that it removes, through continues. ",
    "A narrower implementation or verification subset is not a smaller authorized scope.",
);
const PLAN_WITHDRAWAL: &str = "A step that the user no longer wants goes into withdrawn instead.";
const PLAN_EXPLANATION_DESCRIPTION: &str = "Note shown with the checklist; not with resolve alone.";
const PLAN_WITHDRAWN_DESCRIPTION: &str = concat!(
    "Work that the user no longer wants: it leaves the checklist without counting as done. ",
    "Send it alone or with any other change.",
);
const PLAN_WITHDRAWN_IDS_DESCRIPTION: &str =
    "IDs from step_ids, or open requirement or inventory IDs that no step carries.";
const PLAN_USER_WORDS_DESCRIPTION: &str = concat!(
    "Quote whole sentences from a user message or answer after the work was added. ",
    "They must explicitly withdraw these items and still reflect the user's latest instructions. ",
    "Copy the words exactly, including any typing mistakes. ",
    "They are shown with the checklist. If the user has not said it, ask first.",
);
const UPDATE_PLAN_DESCRIPTION: &str = concat!(
    "Keep the checklist for work with several steps. One call sends one of plan, add, set or inventory.\n",
    r#"Create: {"plan":[{"step":"...","status":"in_progress"},{"step":"...","status":"pending"}]}. The result has revision and step_ids."#, "\n",
    r#"Change: {"expected_revision":"<revision>","set":[{"step_id":"<id>","status":"completed"},{"step_id":"<id>","status":"in_progress"}]}."#, "\n",
    r#"Break down or extend: {"expected_revision":"<revision>","add":[{"step":"...","under":<index>}]}."#, "\n",
    r#"Cannot go on: set the step to {"step_id":"<id>","status":"blocked","reason":"<what is missing>"} and continue with a row in step_states.ready. "#,
    "When nothing is ready, answer and report the blockers.\n",
    "Close: set the last steps completed; the plan is closed when unresolved in the result is empty.\n",
    "In Code Mode the helpers take the latest result as prior: ",
    "await set_plan_status(prior,[[index,status],...]), or await advance_plan_step(prior,completedIndex,nextIndex) to complete one step and start the next. Keep what they return.\n",
    "Before you answer, check unresolved and verification_gap: close actionable gaps, and report real blockers without completing their steps. ",
    "Statuses are your own reports, not proof that the work is correct.",
);

const EXPECTED_REVISION: &str = concat!(
    "The revision you last read, from the latest result or the plan kept after compaction. Send it with every change to an existing plan. ",
    "A stale one changes nothing, and the refusal shows the current rows.",
);

const DISPOSITIONS: &str = concat!(
    "One row per ID: verified for a completed outcome, no_defect only after examining the item and finding none. ",
    "A host-delegation- ID is a task handed to a worker: record what you checked of its result. A follow-up to a worker closes by itself.",
);

const RESOLVE: &str = concat!(
    "Only for a requirement whose step was renamed, split or merged: its first text stays open after the new steps are completed. ",
    "Take its ID from obligations.remaining_operations, or from pending once all steps are completed, where next_operation is resolve. ",
    "Every step that carries it must be completed, at the latest in this call. Send it with plan or set, or alone with expected_revision; ",
    "set_plan_status takes these IDs as its third argument.",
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
    let empty_array = || JsonSchema { max_items: Some(0), ..array() };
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
    let mut inventory = JsonSchema {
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
    if !is_worker {
        const FINDINGS: &str = "Bind a required inventory ID to a unique exact quote (up to 2048 UTF-8 bytes) from one sealed worker criterion, using its assignment and attempt UUIDv7 IDs. A finding is not a disposition.";
        let finding = JsonSchema::object(BTreeMap::from([
            ("id".into(), JsonSchema { max_length: Some(128 + INVENTORY_ID_PREFIX.len() as u64), ..inventory_id() }),
            ("assignment_id".into(), JsonSchema::string(None)),
            ("attempt_id".into(), JsonSchema::string(None)),
            ("criterion_id".into(), JsonSchema::string(None)),
            ("quote".into(), bounded_text(FINDINGS, 2048)),
        ]), Some(vec!["id".into(), "assignment_id".into(), "attempt_id".into(), "criterion_id".into(), "quote".into()]), Some(false.into()));
        inventory.properties.get_or_insert_default().insert("findings".into(), JsonSchema {
            min_items: Some(1), ..JsonSchema::array(finding, None)
        });
        inventory.any_of.get_or_insert_default().push(required_value("findings", nonempty_array()));
        let proposal = JsonSchema::object(BTreeMap::from([
            ("user_words".into(), nonblank_text(PROPOSAL_QUOTE)),
            ("item".into(), nonblank_text(PROPOSAL_GROUP)),
            ("only".into(), JsonSchema {
                min_items: Some(1),
                ..JsonSchema::array(JsonSchema {
                    minimum: Some(1.into()), ..JsonSchema::integer(None)
                }, Some(PROPOSAL_SELECTION.into()))
            }),
        ]), Some(vec!["user_words".into(), "item".into()]), Some(false.into()));
        inventory.properties.get_or_insert_default().insert("proposal".into(), proposal);
        inventory.any_of.get_or_insert_default().push(required_value(
            "proposal", JsonSchema::object(BTreeMap::new(), None, Some(true.into())),
        ));
    }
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
        ("expected_revision".into(), JsonSchema::string(Some(EXPECTED_REVISION.into())).allow_null()),
        ("resolve".into(), JsonSchema::array(JsonSchema::string(None), Some(RESOLVE.into()))),
    ]);
    // An invalid inventory must not hide the inventory/resolve conflict.
    let constraints = vec![JsonSchema::any_of(vec![
        JsonSchema::object(BTreeMap::from([("inventory".into(), JsonSchema::null(None))]), None, None),
        JsonSchema::object(BTreeMap::from([("resolve".into(), empty_array())]), None, None),
    ], None)];
    let any_object = || JsonSchema::object(BTreeMap::new(), None, Some(true.into()));
    let mut actions = vec![
        required_value("plan", array()),
        required_value("add", array()),
        required_value("set", array()),
        required_value("inventory", any_object()),
    ];
    let without_action = || BTreeMap::from([
        ("plan".into(), JsonSchema::null(None)),
        ("add".into(), JsonSchema::null(None)),
        ("set".into(), JsonSchema::null(None)),
        ("inventory".into(), JsonSchema::null(None)),
    ]);
    let mut resolve_alone = without_action();
    resolve_alone.extend([
        ("resolve".into(), nonempty_array()),
        ("expected_revision".into(), JsonSchema {
            pattern: Some(nonblank_text_schema_pattern()),
            ..JsonSchema::string(None)
        }),
        ("explanation".into(), JsonSchema::null(None)),
    ]);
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
            ]), Some(vec!["step_ids".into(), "user_words".into()]), Some(false.into()))
        }.allow_null());
        let mut withdrawn_alone = without_action();
        withdrawn_alone.insert("withdrawn".into(), any_object());
        actions.push(JsonSchema::object(withdrawn_alone, Some(vec!["withdrawn".into()]), None));
        resolve_alone.insert("withdrawn".into(), JsonSchema::null(None));
    }
    actions.push(JsonSchema::object(
        resolve_alone, Some(vec!["resolve".into(), "expected_revision".into()]), None,
    ));
    ToolSpec::Function(ResponsesApiTool {
        name: UPDATE_PLAN_TOOL_NAME.into(),
        description: if is_worker {
            UPDATE_PLAN_DESCRIPTION.into()
        } else {
            format!("{UPDATE_PLAN_DESCRIPTION}{PROPOSAL_HANDOFF}")
        },
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            all_of: Some(constraints),
            one_of: Some(actions),
            ..JsonSchema::object(properties, None, Some(false.into()))
        },
        output_schema: Some(receipts::update_plan_output_schema().into()),
    })
}

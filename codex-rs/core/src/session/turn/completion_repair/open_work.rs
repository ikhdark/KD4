//! Owns the continuation credit for model finals with declared work still open.

use std::collections::BTreeSet;

use codex_protocol::plan_tool::pending::NextOperation;
use codex_tools::CanonicalToolResult;
use serde_json::Value;
use serde_json::json;

use crate::plan_store::PlanExecutionSnapshot;
use crate::plan_store::STEPS_THAT_CANNOT_GO_ON;
use crate::session::Session;
use crate::tool_history::CONTEXT_ORIGIN_PREFIX;

const OPEN_WORK_NOTICE: &str = concat!(
    "Reconcile the listed obligations against current evidence and finish all remaining authorized, actionable work. ",
    "Do not replay settled actions or close obligations from a prose claim. ",
    "In the final answer, distinguish completed work from genuine blockers or verification gaps. ",
    "For each blocker, report the exact next prerequisite.",
);

const INVENTORY_SOURCE: &str = "plan_open_work";
const INVENTORY_POINTER: &str = "/open_obligations";
const STEPS_POINTER: &str = "/unfinished_steps";
/// An inventory that is sent whole needs no read before the model can act on it.
/// Two open dispatches and a few unfinished steps fit.
const WHOLE_BYTES: usize = 4_096;
/// A larger one has to be read from its artifact anyway, so its preview stays short.
const PREVIEW_BYTES: usize = 2_048;
const READ_PAGE_BYTES: usize = 2_048;
const INLINE_ROWS: usize = 8;
/// Sent once for all rows that take a disposition. It does not count toward the limits above, so
/// it never displaces a row.
const DISPOSITION_CALL: &str =
    "tools.update_plan({inventory:{dispositions:[{id:<open obligation ID>,status,evidence:<1-2048 bytes>}]}})";
const FOLLOW_REPAIR_INVENTORY: &str = concat!(
    "Read the retained plan rows and steps. Follow each selector's continuation until rows_exhausted. ",
    "If a row exceeds the read budget, follow read_bytes and its continuations for the exact JSON. ",
    "These are rows at plan_revision, not permission or proof of closure.",
);
const NO_REPAIR_INVENTORY: &str = concat!(
    "The complete repair inventory could not be retained; the inline rows are not complete. ",
    "Keep uninspected obligations open and report any unresolved recovery gap.",
);

const SHORT_TEXT_BYTES: usize = 200;

/// A row that keeps its IDs, operation and recovery calls and shortens only its texts.
fn shortened_row(row: &Value) -> Value {
    let mut row = row.clone();
    let mut shortened = false;
    for (field, value) in row.as_object_mut().into_iter().flatten() {
        // A shortened call would no longer work.
        if field != "owner_recovery" {
            shortened |= shorten_texts(value);
        }
    }
    if shortened {
        row["shortened"] = json!(true);
    }
    row
}

/// Whether a text was too long.
fn shorten_texts(value: &mut Value) -> bool {
    match value {
        Value::String(text) if text.len() > SHORT_TEXT_BYTES => {
            text.truncate(text.floor_char_boundary(SHORT_TEXT_BYTES));
            text.push('…');
            true
        }
        Value::Array(items) => items.iter_mut().fold(false, |any, item| shorten_texts(item) | any),
        Value::Object(fields) => fields.values_mut().fold(false, |any, field| shorten_texts(field) | any),
        _ => false,
    }
}

#[derive(Default)]
pub(in crate::session::turn) struct OpenWorkRepair {
    previous: Option<BTreeSet<String>>,
}

impl OpenWorkRepair {
    pub(super) fn admit(&mut self, plan: &PlanExecutionSnapshot) -> bool {
        let current = plan.obligations.unresolved.iter().cloned().collect::<BTreeSet<_>>();
        // Rewriting the checklist, replacing open IDs, or changing answer
        // format cannot renew credit. Actual closure must reduce known debt.
        if current.is_empty()
            || self.previous.as_ref().is_some_and(|previous| {
                current.len() >= previous.len()
                    || !current.is_subset(previous)
                    || !previous.difference(&current).all(|id| plan.completed_requirement_ids.contains(id))
            })
        {
            return false;
        }
        self.previous = Some(current);
        true
    }
}

pub(super) async fn notice(session: &Session, plan: &PlanExecutionSnapshot, heading: &'static str) -> String {
    let obligations = session.open_work_repair(plan).await;
    format!("{heading} {OPEN_WORK_NOTICE}\n{obligations}")
}

impl Session {
    /// Shared refusal guidance, including the worker seal. A preview is not
    /// an inventory; only publish recovery after exact thread-owned retention.
    #[expect(clippy::expect_used, reason = "Both values are built with these shapes, here or by the plan")]
    pub(crate) async fn open_work_repair(&self, plan: &PlanExecutionSnapshot) -> Value {
        let delegations = self
            .observe_plan_delegations(plan.repair_lineage(), &plan.obligations.unresolved)
            .await;
        let mut full = plan.open_work_repair(&delegations);
        let indexed = full["open_obligations"].as_object().expect("plan repair rows are indexed");
        let steps = full["unfinished_steps"].as_array().expect("plan repair steps are ordered");
        // Like the call shape, the guidance goes along without counting toward the limits.
        let has_steps = !steps.is_empty();
        let takes_disposition = indexed.values()
            .any(|row| row["next_operation"] == json!(NextOperation::InventoryDispositions));
        if indexed.len() <= INLINE_ROWS && steps.len() <= INLINE_ROWS
            && full.to_string().len() <= WHOLE_BYTES
        {
            if takes_disposition {
                full["disposition_call"] = json!(DISPOSITION_CALL);
            }
            if has_steps {
                full["steps_that_cannot_go_on"] = json!(STEPS_THAT_CANNOT_GO_ON);
            }
            return full;
        }

        let ids = indexed.keys().take(INLINE_ROWS).collect::<Vec<_>>();
        let mut preview = json!({
            "plan_revision": plan.revision,
            "status_and_resolution": full["status_and_resolution"],
            "open_obligation_ids": [],
            "open_obligations": {},
            "unfinished_steps": [],
            "omitted_open_obligation_count": indexed.len(),
            "omitted_unfinished_step_count": steps.len(),
        });
        // Keep entire identities and advice rows. Large individual rows are
        // recovered from the same immutable inventory as the rest.
        // The first step and the first row always stay: the model can act on them
        // before it reads the others.
        for (position, step) in steps.iter().take(INLINE_ROWS).enumerate() {
            preview["unfinished_steps"].as_array_mut().expect("ordered preview").push(step.clone());
            if position > 0 && preview.to_string().len() > PREVIEW_BYTES {
                preview["unfinished_steps"].as_array_mut().expect("ordered preview").pop();
                break;
            }
        }
        for id in &ids {
            preview["open_obligation_ids"].as_array_mut().expect("ordered IDs").push(json!(id));
            if preview.to_string().len() > PREVIEW_BYTES {
                preview["open_obligation_ids"].as_array_mut().expect("ordered IDs").pop();
            }
        }
        for (position, id) in ids.into_iter().enumerate() {
            let Some(row) = indexed.get(id) else { continue };
            preview["open_obligations"][id] = row.clone();
            if preview.to_string().len() > PREVIEW_BYTES {
                preview["open_obligations"][id] = shortened_row(row);
            }
            if position > 0 && preview.to_string().len() > PREVIEW_BYTES {
                preview["open_obligations"].as_object_mut().expect("indexed preview").remove(id);
            }
        }
        preview["omitted_open_obligation_count"] = json!(
            indexed.len() - preview["open_obligations"].as_object().expect("indexed preview").len()
        );
        preview["omitted_unfinished_step_count"] = json!(
            steps.len() - preview["unfinished_steps"].as_array().expect("ordered preview").len()
        );
        if takes_disposition {
            preview["disposition_call"] = json!(DISPOSITION_CALL);
        }
        if has_steps {
            preview["steps_that_cannot_go_on"] = json!(STEPS_THAT_CANNOT_GO_ON);
        }

        // The stored rows are an array, so the native structured selector can
        // page over all of them rather than treating the map as a single row.
        let indexed = std::mem::take(&mut full["open_obligations"]);
        full["open_obligations"] = Value::Array(indexed.as_object().expect("indexed rows")
            .iter().map(|(id, row)| {
                let mut row = row.clone();
                row["obligation_id"] = json!(id);
                row
            }).collect());
        let canonical = CanonicalToolResult::json(full);
        let origin = format!("{CONTEXT_ORIGIN_PREFIX}{INVENTORY_SOURCE}");
        match self.retain_exact_source(&origin, &canonical).await {
            Ok(artifact_id) => {
                preview["recovery"] = codex_tool_artifacts::recovery_recipe(&artifact_id, [
                    json!({"kind":"structured","format":"json","pointer":INVENTORY_POINTER,"max_rows":INLINE_ROWS}),
                    json!({"kind":"structured","format":"json","pointer":STEPS_POINTER,"max_rows":INLINE_ROWS}),
                ]);
                let mut bytes = codex_tool_artifacts::byte_recovery_recipe(&artifact_id, canonical.exact_bytes);
                bytes["arguments"]["max_bytes"] = json!(READ_PAGE_BYTES);
                preview["read_bytes"] = bytes;
                preview["canonical_sha256"] = json!(canonical.sha256);
                preview["canonical_bytes"] = json!(canonical.exact_bytes);
                preview["recovery_guidance"] = json!(FOLLOW_REPAIR_INVENTORY);
            }
            Err(_) => preview["recovery_guidance"] = json!(NO_REPAIR_INVENTORY),
        }
        preview
    }
}

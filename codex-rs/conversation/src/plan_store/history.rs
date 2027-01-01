//! Encode staged plan snapshots and validate their ordered replay. Owns the list of lineage maps.

use super::PlanLineage;
use super::PlanRequirement;
use super::RestoredPlanLineage;
use super::StagedPlanUpdate;
use super::StepDetails;
use super::Withdrawal;
use super::WithdrawalOrder;
use super::later_messages::LaterMessages;
use super::later_messages::is_closed;
use super::scope::native_input;
use super::digest_plan_wire;
use codex_protocol::models::ResponseItem;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A content-based CAS identity shared by the live owner and its projections.
/// Each membership hashes the field, key and value together; XOR lets a
/// transition remove the old leaf and add the new leaf without serializing
/// unchanged rows. Durable ordering is separately bound to the exact bytes
/// of each predecessor record, not to this order-independent fingerprint.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct LineageDigest(pub(super) [u8; 32]);

impl LineageDigest {
    #[expect(clippy::expect_used, reason = "lineage leaves contain only JSON-compatible fields")]
    fn toggle(&mut self, field: &str, id: &str, value: &impl Serialize) {
        let mut hasher = Sha256::new();
        serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), &(field, id, value))
            .expect("lineage leaf serializes");
        for (dst, byte) in self.0.iter_mut().zip(hasher.finalize()) {
            *dst ^= byte;
        }
    }

    pub(super) fn revision(self, plan: Option<&UpdatePlanArgs>, complete: bool) -> String {
        digest_plan_wire(&("codex_plan_revision_v2", plan, self.0, complete))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum PlanMapChange<T> {
    Set(T),
    Remove,
}

fn map_changes<T: Clone + Eq + Serialize>(
    field: &str,
    old: &BTreeMap<String, T>,
    new: &BTreeMap<String, T>,
    digest: &mut LineageDigest,
) -> BTreeMap<String, PlanMapChange<T>> {
    let mut changes = BTreeMap::new();
    for (id, old) in old {
        match new.get(id) {
            Some(new) if new == old => {}
            Some(new) => {
                digest.toggle(field, id, old);
                digest.toggle(field, id, new);
                changes.insert(id.clone(), PlanMapChange::Set(new.clone()));
            }
            None => {
                digest.toggle(field, id, old);
                changes.insert(id.clone(), PlanMapChange::Remove);
            }
        }
    }
    for (id, value) in new {
        if !old.contains_key(id) {
            digest.toggle(field, id, value);
            changes.insert(id.clone(), PlanMapChange::Set(value.clone()));
        }
    }
    changes
}

fn apply_map_changes<T: Serialize>(
    field: &str,
    map: &mut BTreeMap<String, T>,
    changes: BTreeMap<String, PlanMapChange<T>>,
    digest: &mut LineageDigest,
) -> bool {
    for (id, change) in changes {
        match change {
            PlanMapChange::Set(value) => {
                digest.toggle(field, &id, &value);
                if let Some(old) = map.insert(id.clone(), value) {
                    digest.toggle(field, &id, &old);
                }
            }
            PlanMapChange::Remove => {
                let Some(old) = map.remove(&id) else {
                    return false;
                };
                digest.toggle(field, &id, &old);
            }
        }
    }
    true
}

// Keep the exact checkpoint and delta domains in sync. The completeness bit
// is separate from lineage rows and cannot be flipped by a delta.
macro_rules! plan_lineage_maps {
    ($($field:ident: $value:ty),+ $(,)?) => {
        #[derive(Default, Deserialize, Serialize)]
        #[serde(deny_unknown_fields)]
        pub(super) struct PlanLineageDelta {
            $(
                #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
                $field: BTreeMap<String, PlanMapChange<$value>>,
            )+
            #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
            resolved_requirements: BTreeMap<String, bool>,
        }

        impl LineageDigest {
            pub(super) fn from_lineage(lineage: &PlanLineage) -> Self {
                // Without `..` a new lineage field fails to compile until this
                // macro lists it for every rule it generates.
                let PlanLineage { $($field,)+ resolved_requirements, lineage_gap: _ } = lineage;
                let mut digest = Self::default();
                $(
                    for (id, value) in $field {
                        digest.toggle(stringify!($field), id, value);
                    }
                )+
                for id in resolved_requirements {
                    digest.toggle("resolved_requirements", id, &());
                }
                digest
            }
        }

        impl PlanLineageDelta {
            pub(super) fn between(old: &PlanLineage, new: &PlanLineage, digest: &mut LineageDigest) -> Self {
                let mut resolved_requirements = BTreeMap::new();
                for id in old.resolved_requirements.difference(&new.resolved_requirements) {
                    digest.toggle("resolved_requirements", id, &());
                    resolved_requirements.insert(id.clone(), false);
                }
                for id in new.resolved_requirements.difference(&old.resolved_requirements) {
                    digest.toggle("resolved_requirements", id, &());
                    resolved_requirements.insert(id.clone(), true);
                }
                Self {
                    $($field: map_changes(stringify!($field), &old.$field, &new.$field, digest),)+
                    resolved_requirements,
                }
            }

            fn apply(self, lineage: &mut PlanLineage, digest: &mut LineageDigest) -> bool {
                $(
                    if !apply_map_changes(stringify!($field), &mut lineage.$field, self.$field, digest) {
                        return false;
                    }
                )+
                for (id, present) in self.resolved_requirements {
                    digest.toggle("resolved_requirements", &id, &());
                    let changed = if present {
                        lineage.resolved_requirements.insert(id)
                    } else {
                        lineage.resolved_requirements.remove(&id)
                    };
                    if !changed {
                        return false;
                    }
                }
                true
            }
        }
    };
}

plan_lineage_maps! {
    requirements: PlanRequirement,
    step_requirements: Vec<String>,
    step_identities: String,
    step_revisions: u64,
    step_details: StepDetails,
    withdrawn: Withdrawal,
}

const PLAN_HISTORY_PREFIX: &str = "<codex_plan_state_v2>\n";
const PLAN_HISTORY_SUFFIX: &str = "\n</codex_plan_state_v2>";

fn plan_history_item(json: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".into(),
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!("{PLAN_HISTORY_PREFIX}{json}{PLAN_HISTORY_SUFFIX}"),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn plan_snapshot_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    let [codex_protocol::models::ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    (role == "developer").then_some(text)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum PlanHistoryBody<C, D> {
    Checkpoint { identity: uuid::Uuid, lineage: C },
    Delta { predecessor: String, changes: D },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PlanHistoryRecord<P, R, C, D> {
    current_plan: P,
    revision: R,
    lineage_complete: bool,
    body: PlanHistoryBody<C, D>,
}

impl StagedPlanUpdate<'_> {
    #[expect(clippy::expect_used, reason = "staging supplies either a predecessor or a checkpoint identity")]
    pub fn snapshot_item(&self) -> ResponseItem {
        let body = if let Some(predecessor) = &self.current.history_head {
            PlanHistoryBody::Delta { predecessor: predecessor.clone(), changes: &self.changes }
        } else {
            PlanHistoryBody::Checkpoint {
                identity: self.checkpoint_identity.expect("staged checkpoint identity"),
                lineage: self.update.lineage.as_ref(),
            }
        };
        let record = PlanHistoryRecord {
            current_plan: &self.update.current,
            revision: self.revision(),
            lineage_complete: !self.update.lineage.lineage_gap,
            body,
        };
        let json = serde_json::to_string(&record).expect("durable plan record serializes");
        self.record_id.get_or_init(|| hex::encode(Sha256::digest(json.as_bytes())));
        plan_history_item(&json)
    }
}

#[derive(Default)]
pub struct PlanHistoryReplay {
    saw_record: bool,
    plan: Option<UpdatePlanArgs>,
    validated: Option<ValidatedPlanHistory>,
    withdrawal_order: WithdrawalOrder,
    later_messages: LaterMessages,
}

struct ValidatedPlanHistory {
    head: String,
    revision: String,
    lineage: PlanLineage,
    digest: LineageDigest,
}

impl PlanHistoryReplay {
    pub fn is_record(item: &ResponseItem) -> bool {
        plan_snapshot_text(item).is_some_and(|text| text.starts_with(PLAN_HISTORY_PREFIX))
    }

    /// Replacement history can preserve a message whose original append was lost.
    /// Its appearance in a checkpoint does not date the user's words.
    pub fn observe_checkpoint(&mut self, items: &[ResponseItem]) {
        for item in items {
            if let Some((id, _)) = native_input(item) {
                if !self.withdrawal_order.has_seen(id.as_str()) && self.plan_is_open() {
                    self.later_messages.earlier_unknown = true;
                }
                self.withdrawal_order.observe_copy(id.as_str());
            }
        }
    }

    /// Consume surviving responses in rollout order, including the native inputs
    /// that establish which words predate each obligation. A broken
    /// link invalidates the lineage, not the visible checklist. No older
    /// checkpoint, projection or review record can bridge the missing bytes.
    pub fn observe(&mut self, item: &ResponseItem) {
        if let Some((id, _)) = native_input(item) {
            self.withdrawal_order.observe_input(id.to_string());
            if self.plan_is_open() {
                self.later_messages.observe(item, false);
            }
            return;
        }
        let Some(text) = plan_snapshot_text(item)
            .and_then(|text| text.strip_prefix(PLAN_HISTORY_PREFIX))
        else {
            return;
        };
        let had_record = std::mem::replace(&mut self.saw_record, true);
        let previous = self.validated.take();
        type Record = PlanHistoryRecord<UpdatePlanArgs, String, PlanLineage, PlanLineageDelta>;
        let Some((json, record)) = text.strip_suffix(PLAN_HISTORY_SUFFIX)
            .and_then(|json| Some((json, serde_json::from_str::<Record>(json).ok()?)))
        else {
            return;
        };
        let head = hex::encode(Sha256::digest(json.as_bytes()));
        // An identical append can be retried after an uncertain writer acknowledgement.
        if previous.as_ref().is_some_and(|prior| prior.head == head) {
            self.validated = previous;
            return;
        }
        self.plan = Some(record.current_plan);
        let (mut lineage, digest) = match record.body {
            PlanHistoryBody::Checkpoint { identity, lineage }
                if !identity.is_nil() && (!had_record || !record.lineage_complete
                    || previous.as_ref().is_some_and(|prior| prior.revision == record.revision)) =>
            {
                let digest = LineageDigest::from_lineage(&lineage);
                (lineage, digest)
            }
            PlanHistoryBody::Delta { predecessor, changes } => {
                let Some(prior) = previous.filter(|prior| {
                    prior.head == predecessor && (!prior.lineage.lineage_gap) == record.lineage_complete
                }) else {
                    return;
                };
                let ValidatedPlanHistory { mut lineage, mut digest, .. } = prior;
                // Historical requirements can change status, not disappear.
                if changes.requirements.values().any(|change| matches!(change, PlanMapChange::Remove))
                    || !changes.apply(&mut lineage, &mut digest)
                {
                    return;
                }
                (lineage, digest)
            }
            PlanHistoryBody::Checkpoint { .. } => return,
        };
        let Some(plan) = self.plan.as_ref() else {
            return;
        };
        let has_missing_scope = lineage.step_requirements.values().flatten()
            .any(|id| !lineage.requirements.contains_key(id))
            || plan.plan.iter().any(|step| {
                !lineage.step_requirements.get(&lineage.step_id(&step.step)).is_some_and(|ids| {
                    ids.iter().any(|id| lineage.requirements.get(id)
                        .is_some_and(|requirement| requirement.text == step.step))
                })
            });
        if has_missing_scope
            || digest.revision(Some(plan), record.lineage_complete) != record.revision
        {
            return;
        }
        lineage.lineage_gap = !record.lineage_complete;
        self.withdrawal_order.observe_work(&lineage);
        self.validated = Some(ValidatedPlanHistory { head, revision: record.revision, lineage, digest });
        if !self.plan_is_open() {
            self.later_messages = Default::default();
        }
    }

    fn plan_is_open(&self) -> bool {
        let lineage = self.validated.as_ref().map(|state| &state.lineage);
        self.plan.as_ref().is_some_and(|plan| !is_closed(plan, lineage))
    }

    /// The ordered event corroborates the checklist but has no lineage of its own.
    pub fn matches_plan_event(&self, plan: &UpdatePlanArgs) -> bool {
        self.plan.as_ref() == Some(plan) && self.validated.is_some()
    }

    pub fn finish(self) -> Option<(Option<UpdatePlanArgs>, RestoredPlanLineage)> {
        if !self.saw_record {
            return None;
        }
        let plan = self.plan;
        let later_messages = self.later_messages;
        let lineage = match self.validated {
            // What the broken link lost may include messages.
            None => {
                let mut restored = RestoredPlanLineage::with_gap(plan.as_ref());
                if restored.later_messages.earlier_unknown {
                    restored.later_messages = LaterMessages { earlier_unknown: true, ..later_messages };
                }
                restored
            }
            Some(state) => RestoredPlanLineage {
                lineage: Arc::new(state.lineage),
                history_head: Some(state.head),
                withdrawal_order: Arc::new(self.withdrawal_order),
                later_messages,
            },
        };
        Some((plan, lineage))
    }
}

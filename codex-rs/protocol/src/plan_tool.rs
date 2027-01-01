//! The plan the model keeps: its checklist arguments and the states of its entries.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

pub mod pending;

/// Starts the obligation ID of an inventory entry, before the entry's own key.
pub const INVENTORY_ID_PREFIX: &str = "inventory:";

/// Starts the key of an inventory entry for a task that was handed to a worker.
pub const DELEGATION_ID_PREFIX: &str = "host-delegation-";

/// The words around the dispatching call's ID.
const DELEGATION_REQUIREMENT: [&str; 2] = [
    "Reconcile delegation from call \"",
    "\": the parent still owns unassigned work and any work left by failed, partial, or canceled attempts.",
];

/// What the parent still owes for a task that it handed to a worker.
pub fn delegation_requirement(call_id: &str) -> String {
    let [opening, remainder] = DELEGATION_REQUIREMENT;
    format!("{opening}{call_id}{remainder}")
}

/// The call that a text of `delegation_requirement` names.
pub fn delegated_call(requirement: &str) -> Option<&str> {
    let [opening, remainder] = DELEGATION_REQUIREMENT;
    requirement.strip_prefix(opening)?.strip_suffix(remainder)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl StepStatus {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

/// What a status update can report beside the row statuses: the step cannot go on.
/// The row itself stays pending, so clients need no further status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepBlock {
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum InventoryStatus {
    Verified,
    NoDefect,
    NotApplicable,
    Blocked,
    Unverified,
}

impl InventoryStatus {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;

    pub const fn closes(self) -> bool {
        match self {
            Self::Verified | Self::NoDefect => true,
            Self::NotApplicable | Self::Blocked | Self::Unverified => false,
        }
    }
}

/// The state of an obligation that the user took back. Only results carry it: no input sets it.
pub const WITHDRAWN: &str = "withdrawn";

/// What a plan update changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum PlanUpdateEffect {
    Initial,
    StructuralRevision,
    StatusOnly,
    ExplanationOnly,
    NoOp,
    AlreadySatisfied,
}

impl PlanUpdateEffect {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;

    /// Whether every row and obligation stays as it was.
    pub const fn is_no_progress(self) -> bool {
        matches!(self, Self::ExplanationOnly | Self::NoOp | Self::AlreadySatisfied)
    }

    /// Whether the checklist keeps the steps that the caller already knows.
    pub const fn keeps_steps(self) -> bool {
        !matches!(self, Self::Initial | Self::StructuralRevision)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct PlanItemArg {
    #[schemars(schema_with = "crate::nonblank_text::nonblank_text_schema")]
    pub step: String,
    pub status: StepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct UpdatePlanArgs {
    /// Explanation of the checklist update.
    #[serde(default)]
    pub explanation: Option<String>,
    /// Checklist rows; at most one row can be in_progress.
    pub plan: Vec<PlanItemArg>,
}

impl<'de> Deserialize<'de> for PlanItemArg {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawPlanItemArg {
            step: String,
            status: StepStatus,
        }

        let raw = RawPlanItemArg::deserialize(deserializer)?;
        validate_plan_step(&raw.step).map_err(serde::de::Error::custom)?;

        Ok(Self {
            step: raw.step,
            status: raw.status,
        })
    }
}

impl<'de> Deserialize<'de> for UpdatePlanArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawUpdatePlanArgs {
            #[serde(default)]
            explanation: Option<String>,
            plan: Vec<PlanItemArg>,
        }

        let raw = RawUpdatePlanArgs::deserialize(deserializer)?;
        validate_plan_items(&raw.plan).map_err(serde::de::Error::custom)?;

        Ok(Self {
            explanation: raw.explanation,
            plan: raw.plan,
        })
    }
}

pub fn validate_plan_step(step: &str) -> Result<(), &'static str> {
    if step.trim().is_empty() {
        Err("plan step cannot be empty")
    } else {
        Ok(())
    }
}

fn validate_plan_items(plan: &[PlanItemArg]) -> Result<(), &'static str> {
    let in_progress_count = plan
        .iter()
        .filter(|item| item.status == StepStatus::InProgress)
        .count();
    if in_progress_count > 1 {
        Err("plan can contain at most one in_progress item")
    } else {
        Ok(())
    }
}


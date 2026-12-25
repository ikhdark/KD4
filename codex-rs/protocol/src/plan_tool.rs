use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

pub mod pending;

/// Starts the obligation ID of an inventory entry, before the entry's own key.
pub const INVENTORY_ID_PREFIX: &str = "inventory:";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Clean,
    ChangesNeeded,
    InsufficientEvidence,
}

impl ReviewVerdict {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum FindingOrigin {
    New,
    PreExisting,
}

impl FindingOrigin {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}


// Types for the TODO tool arguments matching codex-vscode/todo-mcp/src/main.rs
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct PlanItemArg {
    #[schemars(schema_with = "crate::validation::nonblank_text_schema")]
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


//! Wire values shared by pending plan receipts, their schema and compact views.
//! These describe the next action; none of them settles an obligation.
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Pin,
    ApprovedPlan,
    Checklist,
    Inventory,
    Delegation,
    Lineage,
}

impl Kind {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum Owner {
    Agent,
    Parent,
    NativeFollowup,
    PlanStore,
}

impl Owner {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum NextOperation {
    Resolve,
    #[serde(rename = "plan.continues")]
    PlanContinues,
    #[serde(rename = "inventory.dispositions")]
    InventoryDispositions,
    AwaitOwner,
    ReviewGates,
    ReportGap,
    RecoverHistory,
}

impl NextOperation {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

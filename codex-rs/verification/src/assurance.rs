//! Limits on what a command can establish, independent of launch permission,
//! exit status, receipt ownership, freshness and the observed workload result.

mod command_scope;

pub use command_scope::CommandScope;
pub use command_scope::check_only;
pub use command_scope::command_scope;

/// Maximum authority of a recorded disposition. Even a current, authentic
/// binding never establishes semantic correctness or integrated acceptance.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceScope {
    CheckOnly,
    SourceAcquisition,
    DeliveryOnly,
    NotLaunched,
    ReportOnly,
}

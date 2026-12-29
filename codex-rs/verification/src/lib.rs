//! Behavioral evidence and runtime policies. Execution, admission, storage and
//! cancellation stay with their native owners; records are data, not authority.
pub mod adapter;
pub mod assurance;
pub mod attribution;
pub mod background;
pub mod changes;
pub mod delegation;
pub mod intervention;
pub mod ledger;
pub mod read;
pub mod reconciliation;
pub mod recorded;
pub mod recording;
pub mod rerun;
pub mod runs;
pub mod workload;

pub use codex_protocol::artifact::FeatureStatus;

mod runtime;
pub use runtime::RECORDED_CONTRACT;
pub use runtime::WORKLOAD_CONTRACT;

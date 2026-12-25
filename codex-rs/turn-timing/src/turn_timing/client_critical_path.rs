//! Owns the client-side phase totals charged before the first model output.

use std::collections::BTreeMap;

use crate::turn_timing::protocol_snapshot::public_ns;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreFirstModelOutputTiming {
    pub(super) captured_at_ns: u128,
    pub(super) first_request_dispatch_ready_ns: u128,
    pub(super) client_critical_path_ns: u128,
    pub(super) attributed_client_union_ns: u128,
    pub(super) unattributed_pre_output_ns: u128,
    pub(super) history_snapshot_ns: u128,
    pub(super) normalization_ns: u128,
    pub(super) prompt_construction_ns: u128,
    pub(super) request_transformation_ns: u128,
    pub(super) serialization_ns: u128,
    pub(super) transport_readiness_ns: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ClientCriticalPhaseTiming {
    pub(super) preparation_ns: u128,
    pub(super) router_build_ns: u128,
    pub(super) executor_readiness_wait_ns: u128,
    pub(super) startup_prewarm_wait_ns: u128,
    pub(super) persistence_ns: u128,
    pub(super) history_snapshot_ns: u128,
    pub(super) normalization_ns: u128,
    pub(super) prompt_construction_ns: u128,
    pub(super) request_transformation_ns: u128,
    pub(super) serialization_ns: u128,
    pub(super) transport_readiness_ns: u128,
}

impl ClientCriticalPhaseTiming {
    pub(super) fn protocol_phases(&self, saturation_count: &mut u32) -> BTreeMap<String, u64> {
        [
            ("preparation", self.preparation_ns),
            ("router_build", self.router_build_ns),
            ("executor_readiness_wait", self.executor_readiness_wait_ns),
            ("startup_prewarm_wait", self.startup_prewarm_wait_ns),
            ("persistence", self.persistence_ns),
            ("history_snapshot", self.history_snapshot_ns),
            ("normalization", self.normalization_ns),
            ("prompt_construction", self.prompt_construction_ns),
            ("request_transformation", self.request_transformation_ns),
            ("serialization", self.serialization_ns),
            ("transport_readiness", self.transport_readiness_ns),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), public_ns(value, saturation_count)))
        .collect()
    }
}

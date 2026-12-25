//! Projects the exclusive, union and local duration totals.

use codex_protocol::protocol::TurnTimingExclusive;
use codex_protocol::protocol::TurnTimingLocal;
use codex_protocol::protocol::TurnTimingUnions;

use super::public_ms;
use super::public_ns;

pub(super) fn duration_totals(
    profile: &super::super::TurnTimingProfile,
    saturation_count: &mut u32,
) -> (TurnTimingExclusive, TurnTimingUnions, TurnTimingLocal) {
    let exclusive = TurnTimingExclusive {
        model_only_ns: public_ns(profile.exclusive.model_only_ns, saturation_count),
        tool_only_ns: public_ns(profile.exclusive.tool_only_ns, saturation_count),
        model_plus_tool_ns: public_ns(
            profile.exclusive.model_tool_overlap_ns,
            saturation_count,
        ),
        interactive_only_wait_ns: public_ns(
            profile.exclusive.interactive_only_wait_ns,
            saturation_count,
        ),
        interactive_plus_machine_ns: public_ns(
            profile.exclusive.interactive_machine_overlap_ns,
            saturation_count,
        ),
        retry_only_ns: public_ns(profile.exclusive.retry_only_ns, saturation_count),
        orchestration_ns: public_ns(profile.exclusive.orchestration_ns, saturation_count),
        standalone_work_ns: public_ns(
            profile.exclusive.standalone_work_ns,
            saturation_count,
        ),
        finalization_ns: public_ns(profile.exclusive.finalization_ns, saturation_count),
        unclassified_ns: public_ns(profile.exclusive.unclassified_ns, saturation_count),
    };
    let unions = TurnTimingUnions {
        model_active_union_ns: public_ns(profile.unions.model_active_ns, saturation_count),
        model_active_union_ms: public_ms(profile.unions.model_active_ns, saturation_count),
        model_request_wait_union_ns: public_ns(
            profile.unions.model_request_wait_ns,
            saturation_count,
        ),
        model_stream_wait_union_ns: public_ns(
            profile.unions.model_stream_wait_ns,
            saturation_count,
        ),
        model_stream_processing_union_ns: public_ns(
            profile.unions.model_stream_processing_ns,
            saturation_count,
        ),
        tool_active_union_ns: public_ns(profile.unions.tool_active_ns, saturation_count),
        tool_active_union_ms: public_ms(profile.unions.tool_active_ns, saturation_count),
        interactive_wait_union_ns: public_ns(
            profile.unions.interactive_wait_ns,
            saturation_count,
        ),
    };
    let local = TurnTimingLocal {
        preparation_union_ns: public_ns(profile.local.preparation_ns, saturation_count),
        planning_union_ns: public_ns(profile.local.planning_ns, saturation_count),
        planning_exclusive_union_ns: public_ns(
            profile
                .local
                .planning_ns
                .saturating_sub(profile.local.planning_compaction_overlap_ns),
            saturation_count,
        ),
        planning_compaction_overlap_union_ns: public_ns(
            profile.local.planning_compaction_overlap_ns,
            saturation_count,
        ),
        compaction_union_ns: public_ns(profile.local.compaction_ns, saturation_count),
        persistence_union_ns: public_ns(profile.local.persistence_ns, saturation_count),
        serialization_union_ns: public_ns(
            profile.local.serialization_ns,
            saturation_count,
        ),
        router_build_union_ns: public_ns(profile.local.router_build_ns, saturation_count),
        startup_prewarm_wait_union_ns: public_ns(
            profile.local.startup_prewarm_wait_ns,
            saturation_count,
        ),
        executor_readiness_wait_union_ns: public_ns(
            profile.local.executor_readiness_wait_ns,
            saturation_count,
        ),
    };
    (exclusive, unions, local)
}

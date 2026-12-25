//! Derives the time spent starting tool processes.

use codex_protocol::protocol::TurnTiming;
use serde_json::Value;
use serde_json::json;

use crate::turn_timing::wall_clock::Operations;
use crate::turn_timing::wall_clock::length;
use crate::turn_timing::wall_clock::merged;
use crate::turn_timing::wall_clock::ns;
use crate::turn_timing::wall_clock::reasons;
use crate::turn_timing::wall_clock::span;
use crate::turn_timing::wall_clock::status;
use crate::turn_timing::wall_clock::summary;

pub(in crate::turn_timing::wall_clock) fn initialization_burden(ops: &Operations<'_>, timing: &TurnTiming, duration: u64) -> Value {
    let launches = ops
        .tools
        .iter()
        .filter_map(|operation| {
            span(ns(operation.call.handler_entry_at_ms), ns(operation.call.process_spawned_at_ms))
                .map(|(start, end)| (start.min(duration), end.min(duration)))
        })
        .collect::<Vec<_>>();
    let launch_union = length(&merged(launches.clone()));
    let local = &timing.local;
    let components = [
        local.startup_prewarm_wait_union_ns,
        local.executor_readiness_wait_union_ns,
        local.router_build_union_ns,
        launch_union,
    ];
    json!({
        "status": status(&ops.gaps),
        "boundsNs": {
            "lower": components.iter().copied().max().unwrap_or(0),
            "upper": components.iter().copied().fold(0u64, u64::saturating_add),
        },
        "componentsNs": {
            "startupPrewarmWait": local.startup_prewarm_wait_union_ns,
            "executorReadinessWait": local.executor_readiness_wait_union_ns,
            "routerBuild": local.router_build_union_ns,
            "toolProcessLaunchUnion": launch_union,
        },
        "toolProcessLaunch": summary(&launches),
        "gaps": reasons(&ops.gaps),
    })
}

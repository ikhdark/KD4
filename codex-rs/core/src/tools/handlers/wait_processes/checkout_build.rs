//! Checkout build snapshots and bounded, cancellable release notifications.

use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use serde_json::json;
use tokio::time::Instant;

use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
pub(super) use crate::unified_exec::process_manager::checkout_build::BuildStatus;
use crate::unified_exec::process_manager::checkout_build::Scope;
use super::WaitStatus;

pub(super) const DESCRIPTION: &str =
    "Use checkout_build instead of processes and mode to observe recognized builds in the current Git checkout across sessions of this local runtime and home.";
pub(super) const EXCLUSIVE: &str = "checkout_build cannot be combined with processes or mode.";
const REQUEST: &str =
    "status returns busy, released or unknown; wait subscribes until no tracked build remains busy or the budget ends. Unknown means no reliable observation. This is not build success, coverage of external processes, a reservation of the checkout or authorization to edit, and busy is no reason to delay edits.";

codex_protocol::wire_status!(Request {
    Status => "status",
    Wait => "wait",
});

pub(super) fn parameters(timeout: JsonSchema) -> JsonSchema {
    JsonSchema::object(BTreeMap::from([
        ("checkout_build".into(), JsonSchema::string_enum(
            Request::ALL.iter().map(|request| json!(request)).collect(), Some(REQUEST.into()),
        )),
        ("timeout_ms".into(), timeout),
    ]), Some(vec!["checkout_build".into()]), Some(false.into()))
}

pub(super) async fn observe(
    invocation: &ToolInvocation,
    request: Request,
    started: Instant,
    deadline: Instant,
    timeout_status: WaitStatus,
) -> Box<dyn ToolOutput> {
    // A wait that ends early still knows that the build was busy until then.
    let mut build = BuildStatus::Unknown;
    let observation = async {
        let step = &invocation.step_context;
        let environment = step.environments.primary()?;
        let scope = Scope::current(&invocation.session, &step.turn, environment).await?;
        build = scope.observe(/*wait*/ false).await;
        if request == Request::Wait && build == BuildStatus::Busy {
            build = scope.observe(/*wait*/ true).await;
        }
        Some(())
    };
    let status = tokio::select! {
        biased;
        _ = invocation.cancellation_token.cancelled() => WaitStatus::Cancelled,
        _ = tokio::time::sleep_until(deadline) => timeout_status,
        _ = observation => if Instant::now() >= deadline { timeout_status } else { WaitStatus::Completed },
    };
    boxed_tool_output(JsonToolOutput::new(json!({
        "checkout_build": build,
        "status": status,
        "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })))
}

//! Owns what a delivered read tells the next sampling request about itself.

use serde_json::json;

use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;

use super::acquisition::SourceOwner;
use super::arguments::ReadFileArgs;
use super::native_read::native_read_measurement;
use super::packet::ReadPacket;
use super::selection::SourceRead;

pub(super) struct DeliverySignal {
    pub(super) signal: Option<serde_json::Value>,
    /// The whole named file reached the model exactly.
    pub(super) complete_read: bool,
}

pub(super) fn delivery_signal(
    invocation: &ToolInvocation,
    args: &ReadFileArgs,
    source: &SourceRead,
    packet: &mut ReadPacket,
    ordinary_snapshot: bool,
) -> DeliverySignal {
    let ReadPacket { output, projected, successful, delivered_identity, retained, .. } = packet;
    let successful = *successful;
    let delivered_identity = delivered_identity.take();
    let artifact_id = retained.artifact_id.as_ref();
    let origin = &source.origin;
    let mut sampling_signal = None;
    let mut complete_read = false;
    let terminal_read_eligible = ordinary_snapshot && !successful && artifact_id.is_some()
        && matches!(&invocation.source, ToolCallSource::Direct)
        && crate::session::turn::terminal_read_delivery::is_clipped_selection(projected);
    // The display projection may omit a reconstructible URI. Both
    // delivery routes identify the same source; only ranges vary.
    let scope = json!({
        "path": origin.resolved_path, "environment": origin.owner.id(), "canonical_uri": origin.canonical_uri,
    });
    let delivered = if source.budget.script_consumer { output } else { projected };
    let receipt = native_read_measurement(delivered, &scope);
    if delivered_identity.is_some() || terminal_read_eligible || receipt.is_some() {
        let mut signal = delivered_identity.map(|identity| {
            crate::tools::context::semantic_evidence_sampling_signal(json!({
                "source": "read_file",
                "scope": scope,
                "identity": identity,
            }))
        }).unwrap_or_else(|| json!({}));
        if successful && args.path == crate::session::resume_inventory::LOCATOR
            && origin.owner == SourceOwner::HostContext
            && let Some(view) = crate::session::resume_inventory::progress_view(
                &signal["semantic_evidence"]["identity"], args.resume_filter.as_ref(),
            )
        {
            // Retain the immutable snapshot identity for artifact recovery.
            signal["resume_progress_sha256"] = json!(crate::tool_history::sha256(
                view.to_string().as_bytes(),
            ));
        }
        if terminal_read_eligible {
            signal["provider_terminal_read_eligible"] = json!(true);
        }
        if ordinary_snapshot && successful && artifact_id.is_some()
            && matches!(&invocation.source, ToolCallSource::Direct)
        {
            signal["provider_exact_read_offer_eligible"] = json!(true);
        }
        if let Some(mut receipt) = receipt {
            if let Some(decoded) = &origin.decoded_source {
                receipt["sourceSha256"] = json!(decoded.sha256);
            }
            complete_read = ordinary_snapshot && successful
                // Search hydration is measurable, not an exact whole-file read obligation.
                && delivered["results"].as_array().is_some_and(|rows| {
                    rows.iter().all(|row| row["selector"]["kind"] != "search")
                })
                && delivered["file_complete"] == true
                && receipt["ranges"] == json!([[0, receipt["contentBytes"]]]);
            signal["native_read"] = receipt;
        }
        // Recovery handles bind coverage but are not semantic evidence:
        // retaining the same bytes again can allocate a different handle.
        if let Some(artifact_id) = artifact_id {
            signal["source_artifact_id"] = json!(artifact_id);
        }
        sampling_signal = Some(signal);
    }
    DeliverySignal { signal: sampling_signal, complete_read }
}

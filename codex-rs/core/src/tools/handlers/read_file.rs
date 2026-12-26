//! Coordinates one read_file call.

use codex_tools::JsonToolOutput;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

use crate::FunctionCallError;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const MAX_FILE_MIB: usize = 8;
const MAX_FILE_BYTES: usize = MAX_FILE_MIB * 1024 * 1024;

use acquisition::AcquiredSource;
use acquisition::Acquisition;
use acquisition::acquire_source;
use admission::admit_request;
use budget::choose_budget;
use delivered_read::record_delivered_read;
use delivery_signal::DeliverySignal;
use delivery_signal::delivery_signal;
use packet::build_packet;
use projection::fit_projection;
use recovery::settle_recovery;
use selection::select_source;
use snapshot::RetainedSnapshot;
use snapshot::retain_snapshot;
use source_inspection::record_source_inspection;
use unchanged::matches_caller_hash;
use unchanged::unchanged_output;
mod acquisition;
mod admission;
mod arguments;
mod budget;
mod delivered_read;
mod delivery_signal;
mod environment;
mod external_html;
mod failed_read;
mod fixture;
mod historical;
/// Text of an HTML document: block structure as lines, markup removed.
mod html_text;
mod image_assets;
mod locators;
mod native_read;
mod packet;
mod recovery;
mod selection;
mod snapshot;
mod source_fingerprint;
mod source_inspection;
mod unchanged;

pub(super) fn is_host_locator(path: &str) -> bool {
    path.starts_with("context:")
}

mod projection;
mod ranges;
mod spec;
mod unsupported;

use arguments::ReadFileArgs;
use arguments::parse_read_file_arguments;
pub(crate) use arguments::canonical_read_file_arguments;
pub(crate) use arguments::validate_read_file_arguments;
use crate::tools::handlers::read_file::external_html::html_outside_workspace;
use crate::tools::handlers::function_arguments_required;
pub(crate) use crate::tools::handlers::read_file::source_fingerprint::current_file_fingerprint;
pub(crate) use crate::tools::handlers::read_file::source_fingerprint::obligation_source_bytes;
pub(crate) use crate::tools::handlers::read_file::source_fingerprint::obligation_source_fingerprint;
pub(super) use crate::tools::handlers::read_file::source_inspection::attach_source_inspection_evidence;
pub(super) use crate::tools::handlers::read_file::source_inspection::completed_source_inspection_evidence;
pub(super) use crate::tools::handlers::read_file::native_read::canonical_range;
pub(super) use crate::tools::handlers::read_file::native_read::literal_read_ranges;
pub(super) use crate::tools::handlers::read_file::native_read::native_read_measurement;
pub(super) use crate::tools::handlers::read_file::source_inspection::source_inspection_selectors;
pub(crate) use spec::eager_read_file_description;

pub(crate) struct ReadFileHandler;

fn read_cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel(codex_tool_artifacts::source::ranges::READ_FILE_CANCELLED.into())
}

impl ToolExecutor<ToolInvocation> for ReadFileHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("read_file")
    }

    fn spec(&self) -> ToolSpec {
        spec::create_read_file_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let read = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("read_file")));
            };
            let mut args = parse_read_file_arguments(arguments)?;
            let confined = args.confined();
            let script_consumer = matches!(&invocation.source, ToolCallSource::CodeMode { .. });
            admit_request(&invocation, &args, script_consumer)?;
            let turn = &invocation.step_context.turn;
            let AcquiredSource { contents, origin, source_inspection, inspection_proof_error } =
                match acquire_source(&invocation, &mut args).await? {
                    Acquisition::Source(source) => *source,
                    Acquisition::Ranges(output) => return Ok(boxed_tool_output(*output)),
                };
            if invocation.cancellation_token.is_cancelled() {
                return Err(read_cancelled());
            }
            if !origin.from_fixture && origin.git_source.is_none() {
                invocation.session.services.agents_md_manager.note_read(
                    &turn.config, &invocation.step_context.environments,
                    &origin.environment_id, &origin.resolved_path,
                );
            }
            let explicit_selection = args.selectors.is_some();
            // Attached reports are read for their text. Their markup, scripts
            // and styles otherwise fill each page and are replayed by every
            // later request, and single-line documents leave no lines to page
            // by. Workspace files and explicit selections keep exact bytes.
            let render_html = !origin.from_fixture && !explicit_selection
                && origin.decoded_source.is_none()
                && origin.git_source.is_none()
                && source_inspection.is_none()
                && html_outside_workspace(&invocation, &origin.environment_id, &origin.resolved_path);
            // Display-sized continuations remain useful for direct model reads.
            // Script selection itself uses a fixed byte cap, not this budget.
            let budget = choose_budget(
                &invocation,
                script_consumer,
                turn,
                &origin.environment_id,
                explicit_selection,
            )
            .await;
            let (source, selected) = select_source(contents, origin, budget, &mut args, render_html).await?;
            let origin = &source.origin;
            let workspace_activity = if !confined && origin.environment_id == "local" && args.revision.is_none()
                && turn.file_system_sandbox_policy().has_full_disk_read_access() {
                super::workspace::read_activity(turn.config.codex_home.as_path(),
                    std::path::Path::new(&origin.resolved_path), &invocation.session.thread_id.to_string()).await
            } else { None };
            if matches_caller_hash(&source, selected.as_ref(), args.if_source_hash.as_deref()) {
                return Ok(boxed_tool_output(unchanged_output(&invocation, &source, workspace_activity)?));
            }
            let Some(selected) = selected else {
                unreachable!("a matched default preview returns its unchanged receipt above")
            };
            // Explicit selections retain the existing immutable-snapshot contract.
            // Complete default reads stay inline; omitted bytes need one durable
            // snapshot, but selecting them never rereads the file just written.
            // Fixture results are inline only: never consult or populate session storage.
            let retained = if !origin.from_fixture
                && (explicit_selection || selected.continuation.is_some() || source_inspection.is_some())
            {
                retain_snapshot(&invocation, &source.canonical).await
            } else {
                RetainedSnapshot::default()
            };
            let mut packet = build_packet(
                &invocation, &args, &source, selected, retained, workspace_activity, inspection_proof_error,
            )?;
            fit_projection(&mut packet, &source, &invocation).await?;
            settle_recovery(&mut packet, origin.from_fixture);
            // No inspection credit or history mutation for a packet the final
            // guard would reject. Extremely small budgets can fit no envelope.
            if !script_consumer {
                crate::tools::context::ensure_exact_model_delivery(
                    &JsonToolOutput::with_success(packet.projected.clone(), Some(packet.successful)),
                    &invocation,
                )?;
            }
            packet.publish_retained_identity();
            // Ordinary snapshot follow-ups can resolve aliases or reopen by
            // path. Confined reads only offer evidence from the pinned handle.
            let ordinary_snapshot = !confined && origin.module_resolution.is_none() && !origin.from_fixture && source_inspection.is_none()
                && packet.projected.get("inspection_proof_error").is_none()
                && origin.git_source.is_none()
                && origin.decoded_source.is_none()
                && !origin.environment_id.starts_with("host-");
            record_source_inspection(&mut packet, &source, source_inspection, &invocation).await;
            let DeliverySignal { signal, complete_obligation_read } =
                delivery_signal(&invocation, &args, &source, &mut packet, ordinary_snapshot);
            let successful = packet.successful;
            let mut output = JsonToolOutput::with_success(packet.output, Some(successful))
                .with_code_mode_failure_as_data();
            if let Some(signal) = signal {
                output = output.with_sampling_request_signal(signal);
            }
            output = output.with_model_value(packet.projected);
            // Inspection receipts and read history may already be recorded for
            // this undelivered packet; keep that failure's effects unknown.
            crate::tools::context::ensure_exact_model_delivery(&output, &invocation)
                .map_err(|error| FunctionCallError::structured(error.failure()))?;
            if ordinary_snapshot && successful
                && let Some(uri) = output.value()["canonical_uri"].as_str()
            {
                record_delivered_read(&invocation, &args, &source, uri, complete_obligation_read).await;
            }
            Ok(boxed_tool_output(output))
        };
        // Earlier failures precede any receipt or history mutation; this owner
        // only read sources and retained its own snapshot.
        Box::pin(async move {
            read.await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ReadFileHandler {
    fn prepares_during_workspace_baseline(&self) -> bool {
        true
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }

    fn permits_shared_workspace_observation(&self, _payload: &ToolPayload) -> bool {
        true
    }
}

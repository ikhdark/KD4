//! Starting one runtime with its startup timeout.

mod spare_pool;

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc;

use super::EnabledToolCatalog;
use super::OutputAdmission;
use super::Preimages;
use super::RuntimeCommand;
use super::RuntimeConfig;
use super::RuntimeEvent;
use super::RuntimeStart;
use super::RuntimeStartGate;
use super::RuntimeTerminationHandle;
use super::StoredValue;
use super::causal;
use super::completion;
use super::globals;
use super::heap_guard::HeapGuard;
use super::module_loader;
use super::output_projection;
use super::run_runtime;
use crate::TaskFailureHandler;
use crate::session_runtime::CreateCellRequest;
use crate::v8_init::ensure_v8_initialized;
pub(crate) use spare_pool::prewarm_runtime;
use spare_pool::lock_spare_runtime;

const RUNTIME_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

fn create_spare_runtime() -> std::io::Result<std_mpsc::Sender<RuntimeStart>> {
    let (sender, receiver) = std_mpsc::channel::<RuntimeStart>();
    thread::Builder::new()
        .name("code-mode-spare".into())
        .spawn(move || {
            if let Err(error) = ensure_v8_initialized() {
                if let Ok(start) = receiver.recv() {
                    let _ = start.isolate_handle_tx.send(Err(error));
                }
                return;
            }
            // Isolates and contexts never cross threads and never execute a second
            // cell. Only the startup request crosses this one-use channel.
            // Declared first so that it drops after the isolate that points to it.
            let heap_guard = Arc::new(HeapGuard::default());
            let isolate = &mut v8::Isolate::new(v8::CreateParams::default());
            heap_guard.install(isolate);
            isolate.set_host_import_module_dynamically_callback(
                module_loader::dynamic_import_callback,
            );
            isolate.set_promise_reject_callback(completion::promise_rejected);
            isolate.set_promise_hook(causal::promise_hook);
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let prepared = super::receipt_status::prepare(scope).and_then(|statuses| {
                let projector = output_projection::prepare(scope, statuses)?;
                Ok((projector, globals::prepare_helpers(scope, statuses)?))
            });
            let Ok(start) = receiver.recv() else {
                return;
            };
            let event_tx = start.event_tx.clone();
            let failure_handler = start.task_failure_handler.clone();
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                let (projector, helpers) = match prepared {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let _ = start.isolate_handle_tx.send(Err(error));
                        return;
                    }
                };
                run_runtime(scope, projector, helpers, start);
            })) {
                report_runtime_panic(payload, event_tx, failure_handler);
            }
        })?;
    Ok(sender)
}

pub(crate) async fn spawn_runtime_with_catalog(
    stored_values: HashMap<String, StoredValue>,
    preimages: Preimages,
    request: CreateCellRequest,
    enabled_tools: Arc<EnabledToolCatalog>,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    output_admission: Arc<OutputAdmission>,
    task_failure_handler: TaskFailureHandler,
) -> Result<
    (
        std_mpsc::Sender<RuntimeCommand>,
        RuntimeTerminationHandle,
        RuntimeStartGate,
    ),
    String,
> {
    let (command_tx, command_rx) = std_mpsc::channel();
    let runtime_command_tx = command_tx.clone();
    let (isolate_handle_tx, isolate_handle_rx) = tokio::sync::oneshot::channel();
    let (admission_tx, admission_rx) = tokio::sync::oneshot::channel();
    let config = RuntimeConfig {
        worker_scratch: request.worker_scratch,
        tool_call_id: request.tool_call_id,
        enabled_tools,
        source: request.source,
        stored_values,
        preimages,
        default_tool_timeout_ms: request.default_tool_timeout_ms,
        output_admission,
    };

    // A cell needs its own runtime now, not admission to the optional prewarm
    // queue. Take a ready spare, or start a dedicated runtime without the lock.
    let warm_sender = lock_spare_runtime().take();
    let sender = warm_sender
        .map(Ok)
        .unwrap_or_else(create_spare_runtime)
        .map_err(|error| format!("failed to start code mode runtime: {error}"))?;
    let start = RuntimeStart {
        config,
        event_tx,
        command_rx,
        isolate_handle_tx,
        runtime_command_tx,
        admission_rx,
        task_failure_handler,
    };
    if let Err(error) = sender.send(start) {
        // The spare died before accepting work; the returned request has never
        // run and can safely be delivered to a replacement exactly once.
        create_spare_runtime()
            .map_err(|error| error.to_string())?
            .send(error.0)
            .map_err(|_| "code mode runtime unavailable".to_string())?;
    }
    prewarm_runtime();

    let isolate_handle =
        receive_runtime_startup(isolate_handle_rx).await?;
    Ok((
        command_tx,
        isolate_handle.into_inner(),
        RuntimeStartGate(admission_tx),
    ))
}

async fn receive_runtime_startup<T>(
    receiver: tokio::sync::oneshot::Receiver<Result<T, String>>,
) -> Result<T, String> {
    match tokio::time::timeout(RUNTIME_STARTUP_TIMEOUT, receiver).await {
        Ok(Ok(value)) => value,
        Err(_) => Err(format!(
            "code mode runtime initialization exceeded its {}ms timeout",
            RUNTIME_STARTUP_TIMEOUT.as_millis()
        )),
        Ok(Err(_)) => Err("failed to initialize code mode runtime".to_string()),
    }
}

fn report_runtime_panic(
    payload: Box<dyn std::any::Any + Send>,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    task_failure_handler: TaskFailureHandler,
) {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    task_failure_handler(format!("code-mode V8 runtime thread panicked: {message}"));
    let _ = event_tx.send(RuntimeEvent::ThreadPanicked);
}

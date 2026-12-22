use std::collections::HashMap;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use codex_code_mode_protocol::ExecuteRequest;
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
use super::module_loader;
use super::output_projection;
use super::run_runtime;
use crate::TaskFailureHandler;
use crate::v8_init::ensure_v8_initialized;

const RUNTIME_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Most idle prewarmed runtimes the process keeps. Each is a fresh isolate on
/// its own thread that runs one cell and is never returned to the pool.
const MAX_SPARE_RUNTIMES: usize = 4;
/// A pool grown for a burst gives one spare back for each time this long
/// passes without an arrival that found the pool empty.
const SPARE_DEMAND_TTL: Duration = Duration::from_secs(60);

struct SpareRuntime {
    prewarming: usize,
    senders: VecDeque<std_mpsc::Sender<RuntimeStart>>,
    /// Spares to keep ready: one, plus one for each recent arrival that found
    /// none because cells were starting faster than a single spare refills.
    target: usize,
    demand_observed: Option<Instant>,
}

impl SpareRuntime {
    fn take(&mut self) -> Option<std_mpsc::Sender<RuntimeStart>> {
        let sender = self.senders.pop_front();
        if sender.is_none() {
            self.target = (self.target + 1).min(spare_runtime_ceiling());
            self.demand_observed = Some(Instant::now());
        }
        sender
    }

    /// Reserves the prewarms still owed to the target. `senders` plus
    /// `prewarming` never exceeds the ceiling, which bounds idle isolates.
    ///
    /// Also returns the ready spares beyond the target. Dropping a sender
    /// closes its one-use channel, so that spare's thread drops its unused
    /// isolate itself; the caller drops them after releasing the pool lock.
    fn reserve(&mut self) -> (usize, VecDeque<std_mpsc::Sender<RuntimeStart>>) {
        // The pool is only examined here, so one call settles every whole
        // period that passed since the last miss.
        let lapsed = self.demand_observed.map_or(0, |observed| {
            observed.elapsed().as_secs() / SPARE_DEMAND_TTL.as_secs().max(1)
        });
        if self.target > 1 && lapsed > 0 {
            self.target = self
                .target
                .saturating_sub(usize::try_from(lapsed).unwrap_or(usize::MAX))
                .max(1);
            // Advance by whole periods only; a reserve is not a new miss.
            self.demand_observed = self.demand_observed.and_then(|observed| {
                let periods = u32::try_from(lapsed).ok()?;
                observed.checked_add(SPARE_DEMAND_TTL.checked_mul(periods)?)
            });
        }
        let surplus = self
            .senders
            .split_off(self.target.min(self.senders.len()));
        let wanted = self
            .target
            .saturating_sub(self.senders.len() + self.prewarming);
        self.prewarming += wanted;
        (wanted, surplus)
    }
}

/// Prewarming competes with the cells that just started, so it may use at
/// most half the cores and never more than the fixed idle-isolate ceiling.
fn spare_runtime_ceiling() -> usize {
    static CEILING: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CEILING.get_or_init(|| {
        (thread::available_parallelism().map_or(2, usize::from) / 2).clamp(1, MAX_SPARE_RUNTIMES)
    })
}

fn lock_spare_runtime() -> std::sync::MutexGuard<'static, SpareRuntime> {
    static SPARE: Mutex<SpareRuntime> = Mutex::new(SpareRuntime {
        prewarming: 0,
        senders: VecDeque::new(),
        target: 1,
        demand_observed: None,
    });
    SPARE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// Own one prewarm reservation even if the executor discards queued work.
struct SparePrewarm(Option<std_mpsc::Sender<RuntimeStart>>);

impl SparePrewarm {
    fn run(mut self) {
        match create_spare_runtime() {
            Ok(sender) => self.0 = Some(sender),
            Err(error) => tracing::warn!(target: super::TRACE_TARGET, %error, "code mode runtime prewarm failed"),
        }
    }
}

impl Drop for SparePrewarm {
    fn drop(&mut self) {
        let mut spare = lock_spare_runtime();
        spare.senders.extend(self.0.take());
        spare.prewarming = spare.prewarming.saturating_sub(1);
    }
}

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
            let isolate = &mut v8::Isolate::new(v8::CreateParams::default());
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

pub(crate) fn prewarm_runtime() {
    let reservations = {
        // The lock guard is a temporary of this statement only.
        let (wanted, surplus) = lock_spare_runtime().reserve();
        drop(surplus);
        (0..wanted).map(|_| SparePrewarm(None)).collect::<Vec<_>>()
    };
    if reservations.is_empty() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        // Even dispatch to Tokio's blocking pool can start a worker thread.
        // Defer it so an async caller can finish registering its session first.
        drop(handle.spawn(async move {
            for reservation in reservations {
                drop(tokio::task::spawn_blocking(move || reservation.run()));
            }
        }));
    } else {
        reservations.into_iter().for_each(SparePrewarm::run);
    }
}

pub(crate) async fn spawn_runtime_with_catalog(
    stored_values: HashMap<String, StoredValue>,
    preimages: Preimages,
    request: ExecuteRequest,
    enabled_tools: Arc<EnabledToolCatalog>,
    default_tool_timeout_ms: u64,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    output_admission: Arc<OutputAdmission>,
    task_failure_handler: Option<TaskFailureHandler>,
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
    let ExecuteRequest {
        tool_call_id,
        source,
        ..
    } = request;
    let config = RuntimeConfig {
        tool_call_id,
        enabled_tools,
        source,
        stored_values,
        preimages,
        default_tool_timeout_ms,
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
        receive_runtime_startup(isolate_handle_rx, RUNTIME_STARTUP_TIMEOUT).await?;
    Ok((
        command_tx,
        isolate_handle.into_inner(),
        RuntimeStartGate(admission_tx),
    ))
}

async fn receive_runtime_startup<T>(
    receiver: tokio::sync::oneshot::Receiver<Result<T, String>>,
    timeout: Duration,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, receiver).await {
        Ok(Ok(value)) => value,
        Err(_) => Err(format!(
            "code mode runtime initialization exceeded its {}ms timeout",
            timeout.as_millis()
        )),
        Ok(Err(_)) => Err("failed to initialize code mode runtime".to_string()),
    }
}

fn report_runtime_panic(
    payload: Box<dyn std::any::Any + Send>,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    task_failure_handler: Option<TaskFailureHandler>,
) {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    if let Some(task_failure_handler) = task_failure_handler {
        task_failure_handler(format!("code-mode V8 runtime thread panicked: {message}"));
    }
    let _ = event_tx.send(RuntimeEvent::ThreadPanicked);
}

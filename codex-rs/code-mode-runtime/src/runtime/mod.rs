mod callbacks;
mod causal;
mod display_metrics;
mod globals;
mod module_loader;
mod output_projection;
mod timers;
mod value;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::EnabledToolMetadata;
use codex_code_mode_protocol::ExecuteRequest;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::host::MAX_FRAME_BYTES;
use codex_code_mode_protocol::normalize_code_mode_identifier;
use codex_protocol::ToolName;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::TaskFailureHandler;
use crate::v8_init::ensure_v8_initialized;

const RUNTIME_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
/// Frame room for everything a runtime response carries besides its content
/// items: envelope, cell ID, bounded error text (escaping can grow it
/// sixfold), and output-loss counters.
const RUNTIME_RESPONSE_FRAME_RESERVE: usize = 1024 * 1024;
/// Content one cell may buffer, measured as its JSON encoding, so any
/// response assembled from admitted output fits one host IPC frame.
pub(crate) const MAX_BUFFERED_OUTPUT_BYTES: usize =
    MAX_FRAME_BYTES - RUNTIME_RESPONSE_FRAME_RESERVE;
const _: () = assert!(MAX_BUFFERED_OUTPUT_BYTES == 63 * 1024 * 1024);
pub(crate) const MAX_ERROR_TEXT_BYTES: usize = 16 * 1024;
const ERROR_TRUNCATION_SUFFIX: &str = "\n[code mode error truncated]";
const OUTPUT_LIMIT_MESSAGE: &str = "Code mode output was truncated because the cell's buffered output exceeded its 63 MiB encoded limit.";
/// Encoded size of an empty text item plus its array separator: the least any
/// text output adds to the buffered budget beyond its raw bytes.
const TEXT_ITEM_ENCODING_OVERHEAD: usize = r#"{"type":"input_text","text":""}"#.len() + 1;

#[derive(Debug)]
pub(crate) enum RuntimeCommand {
    ToolResponse {
        id: String,
        result: JsonValue,
    },
    ToolError {
        id: String,
        error_text: String,
    },
    ToolResponseAfterDeadline {
        id: String,
        result: JsonValue,
        error_text: String,
    },
    NotificationResponse {
        id: String,
    },
    NotificationError {
        id: String,
        error_text: String,
    },
    TimersReady,
    Terminate,
}

#[derive(Debug)]
pub(crate) enum RuntimeEvent {
    Started,
    ContentItem {
        leading_item: Option<FunctionCallOutputContentItem>,
        item: FunctionCallOutputContentItem,
        admitted_bytes: usize,
    },
    YieldRequested,
    ToolCall {
        id: String,
        causal_predecessors: Option<Vec<String>>,
        name: ToolName,
        kind: CodeModeToolKind,
        input: Option<JsonValue>,
        timeout_ms: u64,
    },
    Notify {
        id: Option<String>,
        call_id: String,
        text: String,
    },
    NestedParentJoined {
        runtime_tool_call_id: String,
        suspended_at: Instant,
        resumed_at: Instant,
    },
    Result {
        stored_value_writes: HashMap<String, StoredValue>,
        error_text: Option<String>,
        output_loss: Option<codex_code_mode_protocol::OutputLoss>,
    },
    ThreadPanicked,
}

/// A session value and the serialized size of its entry, measured once when
/// stored so later cells and commits never reserialize it.
#[derive(Clone, Debug)]
pub(crate) struct StoredValue {
    /// Trusted display edit recipes captured from the tool-owned projector.
    /// Plain JSON values never infer or synthesize these registrations.
    pub(crate) presentation: Option<Arc<JsonValue>>,
    /// Immutable wire representation shared by loads and cell snapshots. A new
    /// allocation also identifies each write revision, including equal values.
    /// Each load parses a fresh JS value, so callers cannot mutate the store.
    pub(crate) serialized: Option<Arc<serde_json::value::RawValue>>,
    /// Transaction-only tombstone; never installed in the committed values map.
    pub(crate) deleted: bool,
    /// Serialized key, value and presentation bytes charged to the session limit.
    pub(crate) bytes: usize,
    /// Keys read by the producing cell. None means the bounded read set
    /// overflowed and the owner must compare the complete snapshot.
    pub(crate) read_dependencies: Option<Arc<HashSet<String>>>,
}

impl StoredValue {
    pub(crate) fn new(key: &str, value: JsonValue) -> Self {
        let serialized: Option<Arc<serde_json::value::RawValue>> =
            serde_json::value::to_raw_value(&value).ok().map(Arc::from);
        let bytes = serialized
            .as_ref()
            .and_then(|json| {
                stored_value_entry_bytes(key, &JsonValue::Null)
                    .checked_sub(4)
                    .and_then(|key_bytes| key_bytes.checked_add(json.get().len()))
            })
            .unwrap_or(usize::MAX);
        Self {
            bytes,
            presentation: None,
            serialized,
            deleted: false,
            read_dependencies: Some(Arc::new(HashSet::new())),
        }
    }

    pub(crate) fn deletion(key: &str) -> Self {
        let mut value = Self::new(key, JsonValue::Null);
        value.deleted = true;
        value
    }

    pub(crate) fn with_presentation(mut self, presentation: Option<JsonValue>) -> Self {
        if let Some(presentation) = presentation {
            let mut counter = JsonByteCounter::default();
            let bytes = serde_json::to_writer(&mut counter, &presentation)
                .map_or(usize::MAX, |()| counter.bytes);
            self.bytes = self.bytes.saturating_add(bytes);
            self.presentation = Some(Arc::new(presentation));
        }
        self
    }
}

pub(crate) struct OutputAdmission {
    state: Mutex<OutputAdmissionState>,
    max_bytes: usize,
    yield_pending: AtomicBool,
}

struct OutputAdmissionState {
    admitted_bytes: usize,
    overflow_reported: bool,
    output_loss: codex_code_mode_protocol::OutputLoss,
}

impl OutputAdmission {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(OutputAdmissionState {
                admitted_bytes: 0,
                overflow_reported: false,
                output_loss: codex_code_mode_protocol::OutputLoss::default(),
            }),
            max_bytes,
            yield_pending: AtomicBool::new(false),
        }
    }

    pub(super) fn admit_yield(&self) -> Option<RuntimeEvent> {
        // Repeated requests while the actor has not observed the first one have
        // the same effect. Keep synchronous JavaScript loops from flooding IPC.
        (!self.yield_pending.swap(true, Ordering::AcqRel)).then_some(RuntimeEvent::YieldRequested)
    }

    pub(crate) fn release_yield(&self) {
        self.yield_pending.store(false, Ordering::Release);
    }

    fn admit(&self, mut item: FunctionCallOutputContentItem) -> Option<RuntimeEvent> {
        loop {
            let admitted_bytes = output_item_bytes(&item);
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(next) = state
                .admitted_bytes
                .checked_add(admitted_bytes)
                .filter(|next| *next <= self.max_bytes)
            {
                state.admitted_bytes = next;
                return Some(RuntimeEvent::ContentItem {
                    leading_item: None,
                    item,
                    admitted_bytes,
                });
            }

            match item {
                FunctionCallOutputContentItem::AttributedText { text, attribution } => {
                    // Attribution is optional. Recheck plain text before reporting loss,
                    // without holding the admission lock while encoding it.
                    drop(state);
                    drop(attribution);
                    item = FunctionCallOutputContentItem::InputText { text };
                }
                _ => return Self::record_loss(&mut state, output_payload_bytes(&item)),
            }
        }
    }

    fn admit_crop(
        &self,
        notice: FunctionCallOutputContentItem,
        image: FunctionCallOutputContentItem,
    ) -> Option<RuntimeEvent> {
        let notice_bytes = output_item_bytes(&notice);
        let image_bytes = output_item_bytes(&image);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next) = state
            .admitted_bytes
            .checked_add(notice_bytes)
            .and_then(|used| used.checked_add(image_bytes))
            .filter(|next| *next <= self.max_bytes)
        else {
            let overflow = Self::record_loss(&mut state, output_payload_bytes(&notice));
            let image_overflow = Self::record_loss(&mut state, output_payload_bytes(&image));
            return overflow.or(image_overflow);
        };
        state.admitted_bytes = next;
        // Keep the pair together across time-based observations and yields.
        Some(RuntimeEvent::ContentItem {
            leading_item: Some(notice),
            item: image,
            admitted_bytes: notice_bytes + image_bytes,
        })
    }

    fn record_loss(state: &mut OutputAdmissionState, bytes: usize) -> Option<RuntimeEvent> {
        state.output_loss.discarded_items = state.output_loss.discarded_items.saturating_add(1);
        state.output_loss.discarded_bytes_lower_bound = state
            .output_loss
            .discarded_bytes_lower_bound
            .saturating_add(bytes as u64);
        if !state.overflow_reported {
            state.overflow_reported = true;
            return Some(RuntimeEvent::ContentItem {
                leading_item: None,
                item: FunctionCallOutputContentItem::InputText {
                    text: OUTPUT_LIMIT_MESSAGE.to_string(),
                },
                admitted_bytes: 0,
            });
        }
        None
    }

    /// Rejects text whose raw bytes alone cannot fit, before copying it out of
    /// V8. Admission still charges the full encoded size after conversion.
    pub(super) fn reject_before_conversion(&self, bytes: usize) -> Option<Option<RuntimeEvent>> {
        self.reject_before_conversion_with_overhead(bytes, TEXT_ITEM_ENCODING_OVERHEAD)
    }

    pub(super) fn reject_before_conversion_with_overhead(
        &self,
        bytes: usize,
        overhead: usize,
    ) -> Option<Option<RuntimeEvent>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let required = bytes.saturating_add(overhead);
        if required <= self.max_bytes.saturating_sub(state.admitted_bytes) {
            return None;
        }
        Some(Self::record_loss(&mut state, bytes))
    }

    fn output_loss(&self) -> Option<codex_code_mode_protocol::OutputLoss> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.output_loss.discarded_items > 0).then(|| state.output_loss.clone())
    }

    pub(crate) fn release(&self, released_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(state.admitted_bytes >= released_bytes);
        state.admitted_bytes = state.admitted_bytes.saturating_sub(released_bytes);
        if state.admitted_bytes == 0 {
            state.overflow_reported = false;
        }
    }
}

/// Bytes an item occupies in a serialized response's content array: its JSON
/// encoding, which matches the host wire item, plus a separator. Escaping is
/// charged, so admitted output fits a frame however much of it is escaped.
fn output_item_bytes(item: &FunctionCallOutputContentItem) -> usize {
    let mut counter = JsonByteCounter::default();
    match serde_json::to_writer(&mut counter, item) {
        Ok(()) => counter.bytes.saturating_add(1),
        Err(_) => usize::MAX,
    }
}

/// Raw payload bytes, a lower bound on what discarding an item loses.
fn output_payload_bytes(item: &FunctionCallOutputContentItem) -> usize {
    match item {
        FunctionCallOutputContentItem::InputText { text }
        | FunctionCallOutputContentItem::AttributedText { text, .. } => text.len(),
        FunctionCallOutputContentItem::InputImage { image_url, .. } => image_url.len(),
    }
}

struct RuntimeStart {
    config: RuntimeConfig,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    command_rx: std_mpsc::Receiver<RuntimeCommand>,
    isolate_handle_tx: tokio::sync::oneshot::Sender<Result<StartupIsolateHandle, String>>,
    runtime_command_tx: std_mpsc::Sender<RuntimeCommand>,
    admission_rx: tokio::sync::oneshot::Receiver<()>,
    task_failure_handler: Option<TaskFailureHandler>,
}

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
            self.demand_observed = Some(Instant::now());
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
            Err(error) => tracing::warn!(%error, "code mode runtime prewarm failed"),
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
            isolate.set_promise_reject_callback(module_loader::promise_rejected);
            isolate.set_promise_hook(causal::promise_hook);
            v8::scope!(let scope, isolate);
            let context = v8::Context::new(scope, Default::default());
            let scope = &mut v8::ContextScope::new(scope, context);
            let prepared = output_projection::prepare(scope)
                .and_then(|projector| Ok((projector, globals::prepare_helpers(scope)?)));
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

/// Dropping this gate before release abandons startup without evaluating user code.
pub(crate) struct RuntimeStartGate(tokio::sync::oneshot::Sender<()>);

impl RuntimeStartGate {
    pub(crate) fn release(self) -> Result<(), String> {
        self.0
            .send(())
            .map_err(|()| "code mode runtime ended before cell admission".to_string())
    }
}

// If startup times out or its caller is cancelled after the runtime sends a handle,
// dropping the unclaimed message still terminates the isolate.
struct StartupIsolateHandle(Option<RuntimeTerminationHandle>);

pub(crate) struct RuntimeTerminationHandle {
    isolate: v8::IsolateHandle,
    command_tx: std_mpsc::Sender<RuntimeCommand>,
}

impl RuntimeTerminationHandle {
    pub(crate) fn terminate_execution(&self) -> bool {
        let terminated = self.isolate.terminate_execution();
        let _ = self.command_tx.send(RuntimeCommand::Terminate);
        terminated
    }
}

impl StartupIsolateHandle {
    #[expect(
        clippy::expect_used,
        reason = "the private startup handle is consumed exactly once"
    )]
    fn into_inner(mut self) -> RuntimeTerminationHandle {
        self.0.take().expect("startup isolate handle")
    }
}

impl Drop for RuntimeTerminationHandle {
    fn drop(&mut self) {
        self.terminate_execution();
    }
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

// Historical bytes only. Scoped to one runtime session, never persisted,
// never a substitute for live file admission or a patch manifest.
pub(crate) type Preimages = Arc<Mutex<VecDeque<(String, String, Arc<str>)>>>;

struct RuntimeConfig {
    preimages: Preimages,
    tool_call_id: String,
    enabled_tools: Arc<EnabledToolCatalog>,
    source: String,
    stored_values: HashMap<String, StoredValue>,
    default_tool_timeout_ms: u64,
    output_admission: Arc<OutputAdmission>,
}

#[derive(Default)]
pub(crate) struct EnabledToolCatalog {
    tools: Vec<EnabledToolMetadata>,
    presentation_names: Vec<String>,
    namespace_aliases: BTreeMap<(String, String), usize>,
    by_global_name: HashMap<String, usize>,
    by_requested_name: HashMap<String, Option<usize>>,
    operation_semantics: HashMap<usize, BTreeMap<String, ToolName>>,
    read_file_full_snapshot: bool,
    input_bytes: usize,
}

enum ScriptToolResolution<'a> {
    Resolved(usize),
    Ambiguous { name: &'a str, registered: bool },
    Missing(&'a str),
}

fn admit_short_aliases(
    candidates: &[Option<String>], registered: &HashMap<String, usize>,
    requested: &HashMap<String, Option<usize>>,
) -> Vec<Option<String>> {
    let mut counts = HashMap::new();
    for candidate in candidates.iter().flatten() {
        *counts.entry(candidate.as_str()).or_insert(0usize) += 1;
    }
    candidates.iter().enumerate().map(|(index, candidate)| {
        candidate.as_ref().filter(|name| counts.get(name.as_str()) == Some(&1)
            && registered.get(name.as_str()).is_none_or(|owner| *owner == index)
            && requested.get(name.as_str()).is_none_or(|owner| *owner == Some(index))).cloned()
    }).collect()
}

impl EnabledToolCatalog {
    pub(crate) fn from_definitions(
        definitions: &[codex_code_mode_protocol::ToolDefinition],
    ) -> Result<Self, String> {
        let mut catalog = Self::new(
            definitions
                .iter()
                .map(|definition| EnabledToolMetadata {
                    global_name: match &definition.tool_name.namespace {
                        Some(namespace)
                            if definition.name == format!("{namespace}.{}", definition.tool_name.name)
                                && normalize_code_mode_identifier(namespace) == *namespace
                                && normalize_code_mode_identifier(&definition.tool_name.name)
                                    == definition.tool_name.name =>
                        {
                            definition.name.clone()
                        }
                        _ => normalize_code_mode_identifier(&definition.name),
                    },
                    tool_name: definition.tool_name.clone(),
                    description: Arc::clone(&definition.description),
                    namespace_description: definition.namespace_description.clone(),
                    kind: definition.kind,
                    default_timeout_ms: definition
                        .default_timeout_ms
                        .map(|timeout| timeout.min(codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS)),
                })
                .collect(),
        )?;
        catalog.configure_operation_semantics(definitions)?;
        // A newer host can serve an older CLI. Use the admitted producer's
        // argument schema, not the host's release or a rejected probe call.
        catalog.read_file_full_snapshot = definitions.iter().any(|definition| {
            definition.tool_name.namespace.is_none()
                && definition.tool_name.name == "read_file"
                && definition.input_schema.as_ref().is_some_and(|schema| {
                    schema.pointer("/properties/full_snapshot/type").and_then(serde_json::Value::as_str)
                        == Some("boolean")
                })
        });
        Ok(catalog)
    }

    fn configure_operation_semantics(
        &mut self,
        definitions: &[codex_code_mode_protocol::ToolDefinition],
    ) -> Result<(), String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Policy {
            operations: BTreeMap<String, ToolName>,
        }

        for (index, definition) in definitions.iter().enumerate() {
            let Some(annotation) = definition
                .input_schema
                .as_ref()
                .and_then(|schema| schema.get("x-codex-native-routing-v1"))
            else {
                continue;
            };
            let policy: Policy = serde_json::from_value(annotation.clone())
                .map_err(|error| format!("invalid native catalog policy: {error}"))?;
            self.input_bytes = self.input_bytes
                .saturating_add(annotation.to_string().len())
                .saturating_add(std::mem::size_of::<Policy>());
            if policy.operations.is_empty() {
                continue;
            }
            if definition.kind != CodeModeToolKind::Function {
                return Err("native operation groups must be function tools".into());
            }
            for (operation, name) in &policy.operations {
                if name == &definition.tool_name || name.namespace != definition.tool_name.namespace
                {
                    return Err("native operation has an incompatible semantic identity".into());
                }
                self.input_bytes = self.input_bytes
                    .saturating_add(operation.len())
                    .saturating_add(name.name.len())
                    .saturating_add(name.namespace.as_ref().map_or(0, String::len))
                    .saturating_add(std::mem::size_of::<(String, ToolName)>());
            }
            // The operation owner is metadata, not a callable catalog entry.
            self.operation_semantics.insert(index, policy.operations);
        }
        Ok(())
    }

    fn operation_semantics<'a>(
        &'a self,
        index: usize,
        input: Option<&'a JsonValue>,
    ) -> Result<Option<(&'a ToolName, &'a JsonValue)>, String> {
        let Some(operations) = self.operation_semantics.get(&index) else {
            return Ok(None);
        };
        let Some(JsonValue::Object(fields)) = input else {
            return Err("native groups require { operation, arguments }".into());
        };
        let Some(JsonValue::String(operation)) = fields.get("operation") else {
            return Err("native group operation must be a string".into());
        };
        let Some(arguments @ JsonValue::Object(_)) = fields.get("arguments") else {
            return Err("native group arguments must be an object".into());
        };
        if fields.len() != 2 {
            return Err("native groups accept only operation and arguments".into());
        }
        let name = operations.get(operation)
            .ok_or_else(|| format!("native operation {operation:?} is unavailable"))?;
        Ok(Some((name, arguments)))
    }

    pub(crate) fn input_bytes(&self) -> usize {
        self.input_bytes
    }

    fn new(mut tools: Vec<EnabledToolMetadata>) -> Result<Self, String> {
        let mut by_global_name: HashMap<String, usize> = HashMap::with_capacity(tools.len());
        for (index, tool) in tools.iter().enumerate() {
            if let Some(existing_index) = by_global_name.get(&tool.global_name) {
                let existing = &tools[*existing_index];
                return Err(format!(
                    "code mode tool identifier collision: `{}` and `{}` both normalize to `{}`",
                    existing.tool_name, tool.tool_name, tool.global_name
                ));
            }
            by_global_name.insert(tool.global_name.clone(), index);
        }
        let mut by_requested_name = HashMap::new();
        for (index, tool) in tools.iter().enumerate() {
            let mut aliases = vec![tool.global_name.clone()];
            // Explicit qualified registrations are namespace-only, not a
            // projection over the generated flat and short aliases.
            if !tool.global_name.contains('.') {
                aliases.push(tool.tool_name.to_string());
                if let Some(namespace) = &tool.tool_name.namespace
                    && !namespace.contains('.')
                {
                    aliases.push(format!("{namespace}.{}", tool.tool_name.name));
                }
            }
            for alias in aliases {
                by_requested_name
                    .entry(alias)
                    .and_modify(|existing| {
                        if *existing != Some(index) {
                            *existing = None;
                        }
                    })
                    .or_insert(Some(index));
            }
        }
        let namespace_roots = tools
            .iter()
            .filter_map(|tool| tool.tool_name.namespace.as_deref())
            .collect::<HashSet<_>>();
        let candidates = tools.iter().map(|tool| {
            if tool.tool_name.namespace.is_none()
                && normalize_code_mode_identifier(&tool.tool_name.name) == tool.tool_name.name
            { return None; }
            // Only shorten the generated canonical name, never arbitrary
            // registration names. A digest prefix is presentation, not identity.
            if tool.global_name != codex_code_mode_protocol::canonical_code_mode_identifier(&tool.tool_name) {
                return None;
            }
            let (prefix, digest) = tool.global_name.rsplit_once("__")?;
            (digest.len() == 64).then(|| format!("{}__{}", &prefix[..prefix.len().min(24)], &digest[..12]))
                .filter(|alias| !namespace_roots.contains(alias.as_str()))
        }).collect::<Vec<_>>();
        let short_aliases = admit_short_aliases(&candidates, &by_global_name, &by_requested_name);
        for (index, alias) in short_aliases.iter().enumerate() {
            if let Some(alias) = alias { by_requested_name.insert(alias.clone(), Some(index)); }
        }
        // Discovery and installation share the same registered namespace paths.
        // A separator inside a flat name does not create a namespace.
        let mut aliases = BTreeMap::new();
        for (index, tool) in tools.iter().enumerate() {
            let member = &tool.tool_name.name;
            let Some(namespace) = &tool.tool_name.namespace else {
                continue;
            };
            if namespace.is_empty() || member.is_empty() {
                continue;
            }
            aliases.entry((namespace.clone(), member.clone()))
                .and_modify(|owner| { if *owner != Some(index) { *owner = None; } })
                .or_insert(Some(index));
        }
        let namespace_aliases = aliases.into_iter().filter_map(|((namespace, member), owner)| {
            owner.filter(|_| !by_global_name.contains_key(&namespace))
                .map(|index| ((namespace, member), index))
        }).collect::<BTreeMap<_, _>>();
        let mut presentation_names = Vec::with_capacity(tools.len());
        for (index, tool) in tools.iter_mut().enumerate() {
            let mut presentation = tool.global_name.clone();
            if let Some(namespace) = &tool.tool_name.namespace {
                let member = &tool.tool_name.name;
                let safe = |name: &str| !name.is_empty()
                    && normalize_code_mode_identifier(name) == name;
                let qualified = format!("{namespace}.{member}");
                if tool.global_name == qualified
                    && (namespace_aliases.get(&(namespace.clone(), member.clone())) != Some(&index)
                        || by_requested_name.get(&qualified) != Some(&Some(index)))
                {
                    return Err(format!("code mode namespace identity collision: {qualified}"));
                }
                if tool.global_name != qualified && safe(namespace) && safe(member)
                    && short_aliases[index].as_ref().is_none_or(|alias| qualified.len() <= alias.len())
                    && namespace_aliases.get(&(namespace.clone(), member.clone())) == Some(&index)
                    && by_requested_name.get(&qualified) == Some(&Some(index))
                {
                    // Rewrite only the generated declaration, not tool prose or
                    // canonical identity. Unknown contract layouts fail closed.
                    // The declaration lives in the core; sections hold bare types.
                    let needle = format!("declare const tools: {{ {}(", tool.global_name);
                    let core = codex_code_mode_protocol::contract_core(&tool.description);
                    let sections = &tool.description[core.len()..];
                    if let Some((before, rest)) = core.rsplit_once(&needle)
                        && let Some((body, after)) = rest.rsplit_once(" };")
                    {
                        tool.description = format!("{before}declare const tools: {{ {namespace}: {{ {member}({body} }} }};{after}{sections}").into();
                        presentation = qualified;
                    }
                }
            }
            if presentation == tool.global_name
                && let Some(short) = &short_aliases[index]
            {
                let needle = format!("declare const tools: {{ {}(", tool.global_name);
                let core = codex_code_mode_protocol::contract_core(&tool.description);
                let sections = &tool.description[core.len()..];
                if let Some((before, rest)) = core.rsplit_once(&needle) {
                    tool.description = format!("{before}declare const tools: {{ {short}({rest}{sections}").into();
                    presentation = short.clone();
                }
            }
            presentation_names.push(presentation);
        }
        let alias_bytes = by_requested_name.keys().fold(
            by_requested_name
                .capacity()
                .saturating_mul(std::mem::size_of::<(String, Option<usize>)>()),
            |bytes, name| bytes.saturating_add(name.len()),
        );
        let input_bytes = tools.iter().fold(alias_bytes, |bytes, tool| {
            bytes
                .saturating_add(std::mem::size_of::<EnabledToolMetadata>())
                .saturating_add(tool.global_name.len().saturating_mul(2))
                .saturating_add(tool.tool_name.name.len())
                .saturating_add(tool.tool_name.namespace.as_ref().map_or(0, String::len))
                .saturating_add(tool.description.len())
                .saturating_add(tool.namespace_description.as_ref().map_or(0, |description| description.len()))
        });
        let input_bytes = presentation_names.iter().fold(input_bytes, |bytes, name|
            bytes.saturating_add(std::mem::size_of::<String>()).saturating_add(name.len()));
        let input_bytes = namespace_aliases.keys().fold(input_bytes, |bytes, (namespace, member)|
            bytes.saturating_add(std::mem::size_of::<((String, String), usize)>())
                .saturating_add(namespace.len()).saturating_add(member.len()));
        Ok(Self {
            tools,
            presentation_names,
            namespace_aliases,
            by_global_name,
            by_requested_name,
            operation_semantics: HashMap::new(),
            read_file_full_snapshot: false,
            input_bytes,
        })
    }

    fn get(&self, index: usize) -> Option<&EnabledToolMetadata> {
        self.tools.get(index)
    }

    fn presentation_name(&self, index: usize) -> &str {
        &self.presentation_names[index]
    }

    fn index_of(&self, global_name: &str) -> Option<usize> {
        self.by_global_name.get(global_name).copied()
    }

    /// Resolves a global name or the `namespace.name` identity that tool
    /// discovery reports for a namespaced tool. Ambiguous identities stay
    /// unresolved rather than dispatching to an arbitrary tool.
    fn resolve_requested_name(&self, requested_name: &str) -> Option<usize> {
        self.by_requested_name
            .get(requested_name)
            .copied()
            .flatten()
    }

    /// `resolve_tool` also accepts the spellings scripts copy from call sites
    /// (`tools.x`) and provider namespaces (`functions.x`), and the bare local
    /// name a provider uses for a namespaced tool when
    /// exactly one tool has it. Registered and ambiguous identities keep their
    /// exact meaning.
    fn script_resolution<'a>(&self, requested_name: &'a str) -> ScriptToolResolution<'a> {
        let name = if self.by_requested_name.contains_key(requested_name) {
            requested_name
        } else {
            requested_name
                .strip_prefix("tools.")
                .or_else(|| {
                    requested_name.strip_prefix("functions.").filter(|name| {
                        !self.resolve_requested_name(name)
                            .is_some_and(|index| self.tools[index].global_name.contains('.'))
                    })
                })
                .unwrap_or(requested_name)
        };
        match self.by_requested_name.get(name) {
            Some(Some(index)) => return ScriptToolResolution::Resolved(*index),
            Some(None) => return ScriptToolResolution::Ambiguous { name, registered: true },
            None => {}
        }
        let mut local_matches = self
            .tools
            .iter()
            .enumerate()
            .filter(|(_, tool)| !tool.global_name.contains('.') && tool.tool_name.name == name)
            .map(|(index, _)| index);
        match (local_matches.next(), local_matches.next()) {
            (Some(index), None) => ScriptToolResolution::Resolved(index),
            (Some(_), Some(_)) => ScriptToolResolution::Ambiguous { name, registered: false },
            _ => ScriptToolResolution::Missing(name),
        }
    }

    fn resolve_script_spelling(&self, requested_name: &str) -> Option<usize> {
        match self.script_resolution(requested_name) {
            ScriptToolResolution::Resolved(index) => Some(index),
            _ => None,
        }
    }

    fn resolution_diagnostic(&self, requested: Option<&str>) -> serde_json::Value {
        let (status, candidates) = match requested
            .filter(|name| !name.trim().is_empty() && name.len() <= 4096)
            .map(|name| self.script_resolution(name))
        {
            Some(ScriptToolResolution::Ambiguous { name, registered }) => {
                let matches = self.tools.iter().filter(|tool| {
                    if !registered {
                        return !tool.global_name.contains('.') && tool.tool_name.name == name;
                    }
                    tool.global_name == name
                        || (!tool.global_name.contains('.') && tool.tool_name.to_string() == name)
                        || name.split_once('.').is_some_and(|(namespace, local_name)| {
                            tool.tool_name.namespace.as_deref() == Some(namespace)
                                && tool.tool_name.name == local_name
                        })
                }).collect();
                ("ambiguous", matches)
            }
            Some(ScriptToolResolution::Missing(name)) => ("not_found", self.tools.iter()
                .filter(|tool| !name.is_empty() && tool.global_name.contains(name)).collect()),
            // An error rendering a property call can refer to an enabled
            // name that is callable through resolve_tool instead.
            Some(ScriptToolResolution::Resolved(index)) => ("not_found", vec![&self.tools[index]]),
            None => ("invalid_name", Vec::new()),
        };
        let total = candidates.len();
        let mut bytes = 0;
        let candidates = candidates
            .into_iter()
            .filter_map(|tool| {
                let size = serde_json::to_string(&tool.global_name).ok()?.len();
                if bytes + size > 2048 {
                    return None;
                }
                bytes += size;
                Some(tool.global_name.clone())
            })
            .take(8)
            .collect::<Vec<_>>();
        serde_json::json!({
            "status": status,
            "omitted_candidate_count": total.saturating_sub(candidates.len()),
            "candidates": candidates,
            "recovery": "Resolve an exact canonical candidate with resolve_tool(name); otherwise use tool_search for capability discovery. No tool was invoked."
        })
    }
}

pub(super) struct RuntimeState {
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    causal: causal::Capture,
    monotonic_origin: std::time::Instant,
    // The stored identity selects the local projection, not the wire callable.
    pending_tool_calls: HashMap<String, (v8::Global<v8::PromiseResolver>, ToolName)>,
    graph_observations: HashMap<String, codex_protocol::timing::observations::Span>,
    output_projector: v8::Global<v8::Function>,
    pending_notifications: HashMap<String, v8::Global<v8::PromiseResolver>>,
    pending_timeouts: HashMap<u64, timers::ScheduledTimeout>,
    unhandled_rejections: Vec<v8::Global<v8::Promise>>,
    untracked_rejections: usize,
    stored_values: HashMap<String, StoredValue>,
    preimages: Preimages,
    total_stored_value_bytes: usize,
    stored_value_writes: HashMap<String, StoredValue>,
    storage_limit_rejected: bool,
    edit_source: Option<String>,
    stored_value_reads: Option<HashSet<String>>,
    enabled_tools: Arc<EnabledToolCatalog>,
    next_tool_call_id: u64,
    tool_functions: HashMap<usize, v8::Global<v8::Function>>,
    next_notification_id: u64,
    next_timeout_id: u64,
    default_tool_timeout_ms: u64,
    tool_call_id: String,
    timer_scheduler: timers::TimerScheduler,
    exit_requested: bool,
    output_admission: Arc<OutputAdmission>,
}

pub(crate) const MAX_OUTSTANDING_CALLBACKS_PER_CELL: usize = 128;
pub(crate) const MAX_SESSION_STORED_VALUES: usize = 256;
pub(crate) const MAX_SESSION_STORED_VALUE_BYTES: usize = 8 * 1024 * 1024;
/// Keys returned by one `listKeys` page when the caller does not ask.
pub(crate) const DEFAULT_LIST_KEYS_LIMIT: u64 = 32;
/// Largest `listKeys` page. A larger request is clamped to this and paged with
/// `next_after`, so the ceiling bounds one result without hiding any key.
/// Public so the tool contract can state the real number to the model.
pub const MAX_LIST_KEYS_LIMIT: u64 = 64;

/// Counts serialized bytes without retaining them.
#[derive(Default)]
pub(crate) struct JsonByteCounter {
    pub(crate) bytes: usize,
}

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn stored_value_entry_bytes(key: &str, value: &JsonValue) -> usize {
    let mut counter = JsonByteCounter::default();
    if serde_json::to_writer(&mut counter, key).is_err()
        || serde_json::to_writer(&mut counter, value).is_err()
    {
        return usize::MAX;
    }
    counter.bytes
}

pub(crate) fn stored_values_with_writes_within_limits(
    current: &HashMap<String, StoredValue>,
    writes: &HashMap<String, StoredValue>,
) -> bool {
    let entry_count = current
        .keys()
        .filter(|key| !writes.contains_key(*key))
        .count()
        + writes.values().filter(|value| !value.deleted).count();
    if entry_count > MAX_SESSION_STORED_VALUES {
        return false;
    }

    current
        .iter()
        .filter(|(key, _)| !writes.contains_key(*key))
        .chain(writes.iter().filter(|(_, value)| !value.deleted))
        .try_fold(0usize, |total, (_, stored)| total.checked_add(stored.bytes))
        .is_some_and(|bytes| bytes <= MAX_SESSION_STORED_VALUE_BYTES)
}

pub(crate) fn apply_stored_value_writes(
    current: &mut HashMap<String, StoredValue>,
    writes: HashMap<String, StoredValue>,
) {
    for (key, mut value) in writes {
        if value.deleted {
            current.remove(&key);
        } else {
            value.read_dependencies = None;
            current.insert(key, value);
        }
    }
}

pub(crate) fn stored_value_limit_message() -> String {
    format!(
        "code mode session storage exceeds its limit of {MAX_SESSION_STORED_VALUES} entries or {MAX_SESSION_STORED_VALUE_BYTES} serialized bytes. Inspect listKeys().usage and paged entry_bytes for charged bytes without loading values; retire only obsolete keys with deleteStored. Preserve completed results; do not rerun their producers."
    )
}

impl RuntimeState {
    pub(super) fn outstanding_callbacks(&self) -> usize {
        self.pending_tool_calls.len() + self.pending_notifications.len()
    }

    pub(super) fn can_admit_callback(&self) -> bool {
        self.outstanding_callbacks() < MAX_OUTSTANDING_CALLBACKS_PER_CELL
    }

    pub(super) fn emit_output(&self, item: FunctionCallOutputContentItem) {
        self.try_emit_output(item);
    }

    pub(super) fn emit_crop(
        &self,
        notice: FunctionCallOutputContentItem,
        image: FunctionCallOutputContentItem,
    ) {
        if !self.exit_requested
            && let Some(event) = self.output_admission.admit_crop(notice, image)
        {
            let _ = self.event_tx.send(event);
        }
    }

    fn try_emit_output(&self, item: FunctionCallOutputContentItem) -> bool {
        !self.exit_requested
            && self
                .output_admission
                .admit(item)
                .is_some_and(|event| {
                    // A zero-charge content event announces overflow; it
                    // does not carry the submitted item.
                    let admitted = matches!(
                        &event,
                        RuntimeEvent::ContentItem { admitted_bytes, .. } if *admitted_bytes != 0
                    );
                    self.event_tx.send(event).is_ok() && admitted
                })
    }

    pub(super) fn stored_value_completion(&mut self) -> HashMap<String, StoredValue> {
        std::mem::take(&mut self.stored_value_writes)
    }
}

pub(super) enum CompletionState {
    Pending,
    Completed {
        stored_value_writes: HashMap<String, StoredValue>,
        error_text: Option<String>,
    },
}

fn run_runtime<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    projector: v8::Global<v8::Function>,
    helpers: globals::PreparedHelpers<'s>,
    start: RuntimeStart,
) {
    let RuntimeStart {
        config,
        event_tx,
        command_rx,
        isolate_handle_tx,
        runtime_command_tx,
        admission_rx,
        ..
    } = start;
    if isolate_handle_tx.is_closed() {
        return;
    }
    let isolate_handle = scope.thread_safe_handle();
    if isolate_handle_tx
        .send(Ok(StartupIsolateHandle(Some(RuntimeTerminationHandle {
            isolate: isolate_handle,
            command_tx: runtime_command_tx.clone(),
        }))))
        .is_err()
    {
        return;
    }
    // Initialization must report its result before the session can admit the
    // cell. The native thread cannot evaluate user code until that admission.
    if admission_rx.blocking_recv().is_err() {
        return;
    }
    let timer_scheduler = timers::TimerScheduler::new(runtime_command_tx);
    let total_stored_value_bytes = config
        .stored_values
        .values()
        .fold(0usize, |total, stored| total.saturating_add(stored.bytes));
    scope.set_slot(RuntimeState {
        event_tx: event_tx.clone(),
        causal: causal::Capture::default(),
        monotonic_origin: std::time::Instant::now(),
        pending_tool_calls: HashMap::new(),
        graph_observations: HashMap::new(),
        output_projector: projector,
        pending_notifications: HashMap::new(),
        pending_timeouts: HashMap::new(),
        unhandled_rejections: Vec::new(),
        untracked_rejections: 0,
        stored_values: config.stored_values,
        preimages: config.preimages,
        total_stored_value_bytes,
        stored_value_writes: HashMap::new(),
        storage_limit_rejected: false,
        edit_source: None,
        stored_value_reads: Some(HashSet::new()),
        enabled_tools: config.enabled_tools,
        next_tool_call_id: 1,
        tool_functions: HashMap::new(),
        next_notification_id: 1,
        next_timeout_id: 1,
        default_tool_timeout_ms: config.default_tool_timeout_ms,
        tool_call_id: config.tool_call_id,
        timer_scheduler,
        exit_requested: false,
        output_admission: config.output_admission,
    });

    causal::install(scope);
    if let Err(error_text) = globals::install_globals(scope, helpers) {
        send_result(scope, &event_tx, HashMap::new(), Some(error_text));
        return;
    }

    let _ = event_tx.send(RuntimeEvent::Started);

    let evaluation = {
        v8::scope!(let scope, scope);
        module_loader::evaluate_main_module(scope, &config.source)
    };
    // A local anchor check can throw before apply_patch_plan ever sees the
    // replacements. Keep only the submitted text, never the module or closures.
    if config.source.len() <= 128 * 1024
        && let Some(state) = scope.get_slot_mut::<RuntimeState>()
    {
        state.edit_source = Some(config.source);
    }
    let pending_promise = match evaluation {
        Ok(pending_promise) => pending_promise,
        Err(error_text) => {
            capture_scope_send_error(scope, &event_tx, Some(error_text));
            return;
        }
    };

    match module_loader::completion_state(scope, pending_promise.as_ref()) {
        CompletionState::Completed {
            stored_value_writes,
            error_text,
        } => {
            send_result(scope, &event_tx, stored_value_writes, error_text);
            return;
        }
        CompletionState::Pending => {}
    }

    let mut pending_promise = pending_promise;
    loop {
        v8::scope!(let scope, scope);
        let root = pending_promise
            .as_ref()
            .map(|promise| v8::Local::new(scope, promise));
        let suspended_at = root
            .as_ref()
            .is_some_and(|promise| promise.state() == v8::PromiseState::Pending)
            .then(Instant::now);
        let Ok(command) = command_rx.recv() else {
            break;
        };
        let wait = suspended_at.map(|suspended_at| (suspended_at, Instant::now()));
        let mut settled_tool_call = None;
        if let RuntimeCommand::ToolResponse { id, .. }
        | RuntimeCommand::ToolError { id, .. }
        | RuntimeCommand::ToolResponseAfterDeadline { id, .. } = &command
            && let Some(state) = scope.get_slot_mut::<RuntimeState>()
        {
            state.causal.waking(Some(id));
        }
        match command {
            RuntimeCommand::Terminate => break,
            RuntimeCommand::ToolResponse { id, result } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "completed",
                    endpoint = "runtime_command_received", "runtime received nested result");
                match module_loader::resolve_tool_response(scope, &id, Ok(result), None) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(error_text) => {
                        capture_scope_send_error(scope, &event_tx, Some(error_text));
                        return;
                    }
                }
            }
            // ToolError can also carry a synthetic wrapper timeout or cancellation.
            RuntimeCommand::ToolError { id, error_text } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "failed",
                    endpoint = "runtime_command_received", "runtime received nested error");
                match module_loader::resolve_tool_response(scope, &id, Err(error_text), None) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(runtime_error) => {
                        capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                        return;
                    }
                }
            }
            RuntimeCommand::NotificationResponse { id } => {
                if let Err(runtime_error) =
                    module_loader::resolve_notification_response(scope, &id, Ok(()))
                {
                    capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                    return;
                }
            }
            RuntimeCommand::ToolResponseAfterDeadline { id, result, error_text } => {
                match module_loader::resolve_tool_response(scope, &id, Err(error_text), Some(result)) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(runtime_error) => {
                        capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                        return;
                    }
                }
            }
            RuntimeCommand::NotificationError { id, error_text } => {
                if let Err(runtime_error) =
                    module_loader::resolve_notification_response(scope, &id, Err(error_text))
                {
                    capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                    return;
                }
            }
            RuntimeCommand::TimersReady => {
                let fired = scope
                    .get_slot::<RuntimeState>()
                    .map(|state| state.timer_scheduler.take_fired())
                    .unwrap_or_default();
                for id in fired {
                    match timers::invoke_timeout_callback(scope, id) {
                        Ok(ControlFlow::Continue(())) => {}
                        Ok(ControlFlow::Break(())) => {
                            capture_scope_send_error(scope, &event_tx, None);
                            return;
                        }
                        Err(runtime_error) => {
                            capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                            return;
                        }
                    }
                    scope.perform_microtask_checkpoint();
                    if let CompletionState::Completed {
                        stored_value_writes,
                        error_text,
                    } = module_loader::completion_state(scope, pending_promise.as_ref())
                    {
                        send_result(scope, &event_tx, stored_value_writes, error_text);
                        return;
                    }
                }
            }
        }

        scope.perform_microtask_checkpoint();
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.causal.waking(None);
        }
        // Every result delivered while the module promise was pending woke
        // the suspended module, whether or not it also settled that promise.
        if let (Some((runtime_tool_call_id, outcome)), Some((suspended_at, resumed_at))) =
            (settled_tool_call, wait)
            && !module_loader::exit_requested(scope)
            && !scope.is_execution_terminating()
        {
            tracing::debug!(
                event.name = "codex.code_mode_nested_tool.runtime_parent_join",
                runtime_tool_call_id = %runtime_tool_call_id,
                outcome = ?outcome,
                "nested tool settlement woke the pending module"
            );
            let _ = event_tx.send(RuntimeEvent::NestedParentJoined {
                runtime_tool_call_id,
                suspended_at,
                resumed_at,
            });
        }
        match module_loader::completion_state(scope, pending_promise.as_ref()) {
            CompletionState::Completed {
                stored_value_writes,
                error_text,
            } => {
                send_result(scope, &event_tx, stored_value_writes, error_text);
                return;
            }
            CompletionState::Pending => {}
        }

        if let Some(promise) = pending_promise.as_ref() {
            let promise = v8::Local::new(scope, promise);
            if promise.state() != v8::PromiseState::Pending {
                pending_promise = None;
            }
        }
    }
}

fn capture_scope_send_error(
    scope: &mut v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    error_text: Option<String>,
) {
    let stored_value_writes = scope
        .get_slot_mut::<RuntimeState>()
        .map(RuntimeState::stored_value_completion)
        .unwrap_or_default();

    send_result(scope, event_tx, stored_value_writes, error_text);
}

fn unawaited_tool_error(scope: &v8::PinScope<'_, '_>) -> Option<String> {
    scope.get_slot::<RuntimeState>().and_then(|state| {
        (!state.pending_tool_calls.is_empty()).then(|| {
            format!(
                "cell completed with {} unawaited tool call(s); outstanding tool work is cancelled",
                state.pending_tool_calls.len()
            )
        })
    })
}

// Drop the oversized backing buffer before notification drain.
fn clip_runtime_error(text: &str) -> String {
    let mut end = MAX_ERROR_TEXT_BYTES - ERROR_TRUNCATION_SUFFIX.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = String::with_capacity(MAX_ERROR_TEXT_BYTES);
    bounded.push_str(&text[..end]);
    bounded.push_str(ERROR_TRUNCATION_SUFFIX);
    bounded
}

fn send_result(
    scope: &v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    mut stored_value_writes: HashMap<String, StoredValue>,
    error_text: Option<String>,
) {
    // Timer exit bypasses completion_state. Every terminal path must reject
    // abandoned tools, including exit(), without replacing an earlier error.
    // Exception rendering may itself call exit(); do not turn that exit into
    // a formatting failure. Outstanding tools still retain their error below.
    let error_text = error_text.filter(|_| {
        !scope.get_slot::<RuntimeState>().is_some_and(|state| state.exit_requested)
    });
    let error_text = error_text.or_else(|| unawaited_tool_error(scope));
    // Catching an admission error and completing successfully can compact and
    // commit retained evidence. A failed quota-exceeding cell is transactional:
    // do not commit the prefix of its writes.
    if error_text.is_some()
        && scope
            .get_slot::<RuntimeState>()
            .is_some_and(|state| state.storage_limit_rejected)
    {
        stored_value_writes.clear();
    }
    // Preserve the normal store transaction, including concurrent read checks,
    // cancellation and quota rejection. Never replay code or replace a user key.
    let mut error_text = error_text;
    if let Some(error) = error_text.as_mut()
        && !error.contains("\nHelper ")
        && let Some(state) = scope.get_slot::<RuntimeState>()
        && state.next_tool_call_id == 1
        && state.next_notification_id == 1
        && !state.storage_limit_rejected
        && let Some(source) = &state.edit_source
        // A previously stored builder can fail inside its own anchor check.
        // The caller's source need not name a patch or storage operation.
        && (state.stored_value_reads.as_ref().is_none_or(|reads| !reads.is_empty())
            || ["apply_patch", "replace", "store("].iter().any(|marker| source.contains(*marker)))
        && state.stored_values.keys().filter(|key| key.starts_with("edit_source:")).count() < 4
    {
        let key = format!("edit_source:{}", uuid::Uuid::new_v4());
        if !state.stored_values.contains_key(&key) && !stored_value_writes.contains_key(&key) {
            let draft = StoredValue::new(&key, JsonValue::String(source.clone()));
            if state.stored_values.len() < MAX_SESSION_STORED_VALUES
                && state.total_stored_value_bytes.saturating_add(draft.bytes) <= MAX_SESSION_STORED_VALUE_BYTES
            {
                stored_value_writes.insert(key.clone(), draft);
                error.push_str(&format!(
                    "\nDraft source: load({key:?}) after store commit. Reuse only needed text; revalidate anchors and guards, do not replay the cell. Retire with deleteStored."
                ));
            }
        }
    }
    if !stored_value_writes.is_empty() {
        let reads = scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.stored_value_reads.clone())
            .map(Arc::new);
        for stored in stored_value_writes.values_mut() {
            stored.read_dependencies = reads.clone();
        }
    }
    let error_text = error_text.map(|text| {
        if let Some((diagnostic, graph)) = text.split_once("\nHelper results:\n")
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let evidence_prefix = format!("Code mode helper evidence {}\n", uuid::Uuid::new_v4());
            let evidence_text = format!("{evidence_prefix}{text}");
            let evidence_bytes = evidence_text.len();
            // The full item uses the normal bounded output owner. The core
            // hides it only after matching this host envelope and exact size;
            // admission loss remains explicit and never authorizes replay.
            state.emit_output(FunctionCallOutputContentItem::InputText { text: evidence_text });
            let nodes = graph
                .starts_with("{\n")
                .then(|| value::decode_helper_graph(graph))
                .flatten();
            let nodes = nodes.as_ref().and_then(JsonValue::as_object);
            let first_node_line = diagnostic.bytes().filter(|byte| *byte == b'\n').count() + 5;
            let mut summaries = Vec::new();
            let mut summary_bytes = 2;
            for (index, (id, node)) in nodes.into_iter().flat_map(|nodes| nodes.iter()).enumerate() {
                let summary = serde_json::json!({
                    "node_id": id,
                    "status": node.get("status").and_then(JsonValue::as_str)
                        .filter(|status| matches!(*status, "fulfilled" | "rejected" | "skipped")),
                    "input_index": node.get("input_index").and_then(JsonValue::as_u64),
                    "evidence_line": first_node_line + index,
                    "evidence_complete": node.get("_codex_evidence").is_none_or(|metadata| metadata["complete"] != false),
                });
                summary_bytes += summary.to_string().len() + 1;
                if summaries.len() >= 16 || summary_bytes > 4096 { break; }
                summaries.push(summary);
            }
            let mut end = diagnostic.len().min(1024);
            while !diagnostic.is_char_boundary(end) { end -= 1; }
            let omitted_node_summaries = nodes.map_or(0, |nodes| nodes.len().saturating_sub(summaries.len()));
            return serde_json::json!({
                "kind": "code_mode_helper_failure", "version": 1,
                "diagnostic": &diagnostic[..end],
                "evidence_prefix": evidence_prefix, "evidence_bytes": evidence_bytes,
                "node_count": nodes.map(serde_json::Map::len),
                "omitted_node_summaries": omitted_node_summaries,
                "nodes": summaries,
                "evidence_complete": nodes.is_some_and(|nodes| nodes.values().all(|node|
                    node.get("_codex_evidence").is_none_or(|metadata| metadata["complete"] != false))),
                "retry_safe": false,
            }).to_string();
        }
        if let Some((diagnostic, _)) = text.split_once("\nHelper evidence:\n")
            && text.len() > 1024
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let prefix = format!("Code mode helper evidence {}\n", uuid::Uuid::new_v4());
            let bytes = prefix.len() + text.len();
            if state.try_emit_output(FunctionCallOutputContentItem::InputText {
                text: format!("{prefix}{text}"),
            }) {
                let mut end = diagnostic.len().min(640);
                while !diagnostic.is_char_boundary(end) { end -= 1; }
                return serde_json::json!({
                    "kind":"code_mode_helper_failure", "version":1, "attachment":"evidence",
                    "diagnostic":&diagnostic[..end], "evidence_prefix":prefix,
                    "evidence_bytes":bytes, "retry_safe":false,
                }).to_string();
            }
            return clip_runtime_error(&text);
        }
        if text.len() > MAX_ERROR_TEXT_BYTES {
            // Error frames stay small, but settled helper evidence belongs
            // in the existing bounded content/artifact path before clipping.
            if text.contains("\nHelper ")
                && let Some(state) = scope.get_slot::<RuntimeState>()
            {
                state.emit_output(FunctionCallOutputContentItem::InputText { text: text.clone() });
            }
            return clip_runtime_error(&text);
        }
        text
    });
    let _ = event_tx.send(RuntimeEvent::Result {
        stored_value_writes,
        output_loss: scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.output_admission.output_loss()),
        error_text,
    });
}

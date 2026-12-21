mod callbacks;
mod conversions;
mod lifecycle;

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use codex_code_mode_protocol::NestedCancellation;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use self::callbacks::CallbackCompletion;
use self::callbacks::NotificationInvocation;
use self::callbacks::finish_callbacks;
use self::callbacks::report_task_result;
use self::callbacks::spawn_notification;
use self::callbacks::spawn_tool;
use self::conversions::cell_tool_kind;
use self::conversions::output_item;
use self::conversions::runtime_request;
use self::lifecycle::CellCommand;
pub(crate) use self::lifecycle::CellError;
pub(crate) use self::lifecycle::CellEventFuture;
pub(crate) use self::lifecycle::CellHandle;
pub(crate) use self::lifecycle::CellHost;
use self::lifecycle::CellResponse;
pub(crate) use self::lifecycle::CellState;
pub(crate) use self::lifecycle::CellToolCall;
pub(crate) use self::lifecycle::CompletionCommit;
use self::lifecycle::CompletionDelivery;
use self::lifecycle::ObservationDelivery;
use self::lifecycle::ObservationSender;
pub(crate) use self::lifecycle::prepend_initial_yield;
use crate::TaskFailureHandler;
use crate::runtime::MAX_BUFFERED_OUTPUT_BYTES;
use crate::runtime::OutputAdmission;
use crate::runtime::RuntimeCommand;
use crate::runtime::RuntimeEvent;
use crate::runtime::StoredValue;
use crate::session_runtime::CellEvent;
use crate::session_runtime::CreateCellRequest as CellRequest;
use crate::session_runtime::ObserveMode;
use crate::session_runtime::OutputItem;
use crate::session_runtime::ToolName as CellToolName;
use crate::session_runtime::materialize_terminal_parts;
use crate::session_runtime::output_items_resident_bytes;
use crate::session_runtime::with_terminal_copy_budget;

const STATE_CHANGE_COMPLETION_GRACE: Duration = Duration::from_millis(500);
const DECISION_IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
// Only one observer is active; bound queued arrival bursts independently of runtime events.
const OBSERVATION_COMMAND_CAPACITY: usize = 16;
const OBSERVATION_COMMAND_BURST: usize = 16;

pub(crate) struct CellActor;

impl CellActor {
    pub(crate) async fn prepare<H: CellHost>(
        request: CellRequest,
        catalog: Arc<crate::runtime::EnabledToolCatalog>,
        stored_values: HashMap<String, StoredValue>,
        preimages: crate::runtime::Preimages,
        host: Arc<H>,
        initial_observe_mode: ObserveMode,
        cell_state: Arc<CellState>,
        task_failure_handler: Option<TaskFailureHandler>,
    ) -> Result<
        (
            CellHandle,
            CellEventFuture,
            impl Future<Output = ()> + Send + 'static,
            crate::runtime::RuntimeStartGate,
        ),
        String,
    > {
        let default_tool_timeout_ms = request.default_tool_timeout_ms;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::channel(OBSERVATION_COMMAND_CAPACITY);
        let (initial_response_tx, initial_response_rx) = oneshot::channel();
        let output_admission = Arc::new(OutputAdmission::new(MAX_BUFFERED_OUTPUT_BYTES));
        let (runtime_tx, runtime_terminate_handle, start_gate) = crate::runtime::spawn_runtime_with_catalog(
            stored_values,
            preimages,
            runtime_request(request),
            catalog,
            default_tool_timeout_ms,
            event_tx,
            Arc::clone(&output_admission),
            task_failure_handler.clone(),
        )
        .await?;
        let handle = CellHandle::new(command_tx, Arc::clone(&cell_state));
        let task = run_cell(
            host,
            CellContext {
                runtime_tx,
                runtime_terminate_handle,
                cell_state,
                output_admission,
            },
            event_rx,
            command_rx,
            Observer {
                mode: initial_observe_mode,
                response_tx: initial_response_tx,
            },
            task_failure_handler,
        );
        let initial_response = Box::pin(async move {
            let response = initial_response_rx.await.unwrap_or(Err(CellError::Closed))?;
            Ok(response.into_event().await)
        });
        Ok((handle, initial_response, task, start_gate))
    }
}

struct CellContext {
    runtime_tx: std::sync::mpsc::Sender<RuntimeCommand>,
    runtime_terminate_handle: crate::runtime::RuntimeTerminationHandle,
    cell_state: Arc<CellState>,
    output_admission: Arc<OutputAdmission>,
}

struct Observer {
    mode: ObserveMode,
    response_tx: ObservationSender,
}

struct RuntimeCompletion {
    writes: HashMap<String, StoredValue>,
    error_text: Option<String>,
    output_loss: Option<codex_code_mode_protocol::OutputLoss>,
}

enum FinalizationStep {
    CallbacksDrained(RuntimeCompletion),
    Committed(Option<CellEvent>),
}

type Finalization = std::pin::Pin<Box<dyn Future<Output = FinalizationStep> + Send>>;

async fn run_cell<H: CellHost>(
    host: Arc<H>,
    context: CellContext,
    mut event_rx: mpsc::UnboundedReceiver<RuntimeEvent>,
    command_rx: mpsc::Receiver<CellCommand>,
    initial_observer: Observer,
    task_failure_handler: Option<TaskFailureHandler>,
) {
    let CellContext {
        runtime_tx,
        runtime_terminate_handle,
        cell_state,
        output_admission,
    } = context;
    let cancellation_token = cell_state.cancellation_token();
    let tool_cancellation = cell_state.tool_cancellation();
    let notification_cancellation_token = cancellation_token.child_token();
    let mut content_items = Vec::new();
    let mut admitted_output_bytes = 0usize;
    let mut observer = Some(initial_observer);
    let mut termination = false;
    let mut runtime_closed = false;
    let mut runtime_failure_reported = false;
    let mut yield_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    // Keep the item and byte boundary while no observer owns an explicit yield.
    // Output produced afterward belongs to the subsequent observation.
    let mut pending_explicit_yield: Option<(usize, usize)> = None;
    let mut notification_tasks = JoinSet::new();
    let mut tool_tasks = JoinSet::new();
    let mut command_rx = Some(command_rx);
    let mut command_streak = 0;
    let mut queued_event = None;
    let mut finalization: Option<Finalization> = None;
    let drain = |completion, mut notifications: JoinSet<()>, mut tools: JoinSet<()>| -> Finalization {
        let notification_cancellation_token = notification_cancellation_token.clone();
        let tool_cancellation = tool_cancellation.clone();
        let task_failure_handler = task_failure_handler.clone();
        Box::pin(async move {
            finish_callbacks(
                &notification_cancellation_token,
                &tool_cancellation,
                &mut notifications,
                &mut tools,
                CallbackCompletion::DrainNotifications,
                task_failure_handler.as_ref(),
            ).await;
            FinalizationStep::CallbacksDrained(completion)
        })
    };
    loop {
        // Observation floods cannot keep an already-ready runtime event below
        // the biased command branch indefinitely. An idle runtime still lets
        // commands progress without waiting for a new runtime event.
        if !runtime_closed && queued_event.is_none()
            && command_streak >= OBSERVATION_COMMAND_BURST
        {
            queued_event = match event_rx.try_recv() {
                Ok(event) => Some(Some(event)),
                Err(mpsc::error::TryRecvError::Disconnected) => Some(None),
                Err(mpsc::error::TryRecvError::Empty) => None,
            };
        }
        let event_is_queued = queued_event.is_some();
        tokio::select! {
            biased;
            _ = cancellation_token.cancelled(), if !termination => {
                termination = true;
                yield_timer = None;
                drop(command_rx.take());
                begin_termination(&runtime_terminate_handle, &tool_cancellation);
                notification_cancellation_token.cancel();
                if runtime_closed && finalization.is_none() {
                    finish_callbacks(
                        &notification_cancellation_token,
                        &tool_cancellation,
                        &mut notification_tasks,
                        &mut tool_tasks,
                        CallbackCompletion::Cancel,
                        task_failure_handler.as_ref(),
                    ).await;
                    finish_termination(
                        &cell_state,
                        observer.take().map(|observer| observer.response_tx),
                        CellEvent::Terminated {
                            content_items: std::mem::take(&mut content_items),
                        },
                    );
                    break;
                }
            }
            _ = async {
                if let Some(yield_timer) = yield_timer.as_mut() {
                    yield_timer.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                yield_timer = None;
                if matches!(observer.as_ref().map(|observer| observer.mode), Some(ObserveMode::Decision)) {
                    content_items.push(OutputItem::Text {
                        text: "Code-mode wait idle for 10 minutes without output or a nested-call completion. The cell is still running, not terminated. Inspect its state before waiting again; do not restart uncertain work.".to_string(),
                    });
                }
                finish_yield_delivery(
                    send_observer_event(
                        observer.take(),
                        CellEvent::Yielded {
                            content_items: std::mem::take(&mut content_items),
                        },
                    ),
                    &mut content_items,
                    &mut admitted_output_bytes,
                    output_admission.as_ref(),
                );
            }
            next_finalization = async {
                match finalization.as_mut() {
                    Some(future) => future.await,
                    None => std::future::pending().await,
                }
            } => {
                match next_finalization {
                    FinalizationStep::CallbacksDrained(completion) => {
                        if termination || cancellation_token.is_cancelled() {
                            finish_termination(
                                &cell_state,
                                observer.take().map(|observer| observer.response_tx),
                                CellEvent::Terminated {
                                    content_items: std::mem::take(&mut content_items),
                                },
                            );
                            break;
                        }
                        let pending_yield_items = pending_explicit_yield.take().map(|(item_count, _)| {
                            let later_items = content_items.split_off(item_count);
                            std::mem::replace(&mut content_items, later_items)
                        });
                        let event = CellEvent::Completed {
                            content_items: std::mem::take(&mut content_items),
                            error_text: completion.error_text,
                            output_loss: completion.output_loss,
                        };
                        let host = Arc::clone(&host);
                        let cell_state = Arc::clone(&cell_state);
                        finalization = Some(Box::pin(async move {
                            let (pending_yield, commit_yield) = match pending_yield_items {
                                Some(items) => {
                                    let bytes = output_items_resident_bytes(&items);
                                    with_terminal_copy_budget(bytes, move || {
                                        let copy = items.clone();
                                        (Some(items), Some(copy))
                                    }).await
                                }
                                None => (None, None),
                            };
                            let rejected = match host.commit_completion(
                                completion.writes,
                                event,
                                commit_yield,
                                cell_state,
                            ).await {
                                CompletionCommit::Committed => None,
                                CompletionCommit::Rejected(event) => {
                                    let (event, pending_yield) =
                                        materialize_terminal_parts(event, pending_yield.map(Arc::new)).await;
                                    Some(prepend_initial_yield(event, pending_yield))
                                }
                            };
                            FinalizationStep::Committed(rejected)
                        }));
                    }
                    FinalizationStep::Committed(rejected) => {
                        match cell_state.deliver_completion(observer.take().map(|observer| observer.response_tx)) {
                            CompletionDelivery::Delivered | CompletionDelivery::Buffered => break,
                            CompletionDelivery::Rejected(response_tx) => {
                                finish_termination(
                                    &cell_state,
                                    response_tx,
                                    CellEvent::Terminated {
                                        content_items: rejected_completion_content(rejected),
                                    },
                                );
                                break;
                            }
                        }
                    }
                }
            }
            maybe_command = async {
                match command_rx.as_mut() {
                    Some(command_rx) => command_rx.recv().await,
                    None => std::future::pending::<Option<CellCommand>>().await,
                }
            }, if !event_is_queued => {
                command_streak = command_streak.saturating_add(1);
                let Some(CellCommand::Observe { mode, response_tx }) = maybe_command else {
                    tool_cancellation.cancel_with(codex_code_mode_protocol::CancellationCause::RuntimeShutdown);
                    continue;
                };
                if response_tx.is_closed() {
                    continue;
                }
                let response_tx = if finalization.is_some() {
                    // The state commit may be visible while owned publication is
                    // still pending. Do not let a later observer claim it ahead
                    // of the actor's current observer or drop finalization.
                    response_tx
                } else {
                    match cell_state.route_observation(response_tx) {
                        ObservationDelivery::Running(response_tx) => response_tx,
                        ObservationDelivery::Delivered => break,
                        ObservationDelivery::Buffered | ObservationDelivery::Closed => continue,
                    }
                };
                if observer
                    .as_ref()
                    .is_some_and(|observer| observer.response_tx.is_closed())
                {
                    observer = None;
                    yield_timer = None;
                }
                if observer.is_some() || termination {
                    let _ = response_tx.send(Err(CellError::Busy));
                    continue;
                }
                observer = Some(Observer { mode, response_tx });
                if let Some((item_count, byte_count)) = pending_explicit_yield.take() {
                    let later_items = content_items.split_off(item_count);
                    let delivery = send_observer_event(
                        observer.take(),
                        CellEvent::ExplicitYield {
                            content_items: std::mem::replace(&mut content_items, later_items),
                        },
                    );
                    let mut delivered_bytes = byte_count;
                    if delivery.is_ok() {
                        output_admission.release_yield();
                        admitted_output_bytes = admitted_output_bytes.saturating_sub(byte_count);
                    } else {
                        pending_explicit_yield = Some((item_count, byte_count));
                    }
                    finish_yield_delivery(delivery, &mut content_items, &mut delivered_bytes, output_admission.as_ref());
                }
                yield_timer = observer
                    .as_ref()
                    .and_then(|observer| observer_timer(observer, !content_items.is_empty()));
            }
            maybe_event = async {
                if let Some(event) = queued_event.take() {
                    event
                } else if runtime_closed {
                    std::future::pending::<Option<RuntimeEvent>>().await
                } else {
                    event_rx.recv().await
                }
            } => {
                command_streak = 0;
                let Some(event) = maybe_event else {
                    runtime_closed = true;
                    if termination || cancellation_token.is_cancelled() {
                        finish_callbacks(
                            &notification_cancellation_token,
                            &tool_cancellation,
                            &mut notification_tasks,
                            &mut tool_tasks,
                            CallbackCompletion::Cancel,
                            task_failure_handler.as_ref(),
                        ).await;
                        finish_termination(
                            &cell_state,
                            observer.take().map(|observer| observer.response_tx),
                            CellEvent::Terminated {
                                content_items: std::mem::take(&mut content_items),
                            },
                        );
                        break;
                    }
                    if !runtime_failure_reported
                        && let Some(task_failure_handler) = &task_failure_handler
                    {
                        runtime_failure_reported = true;
                        task_failure_handler(
                            "code-mode V8 runtime thread ended unexpectedly".to_string(),
                        );
                    }
                    finalization = Some(drain(
                        RuntimeCompletion {
                            writes: HashMap::new(),
                            error_text: Some(codex_code_mode_protocol::RUNTIME_ENDED.to_string()),
                            output_loss: None,
                        },
                        std::mem::take(&mut notification_tasks),
                        std::mem::take(&mut tool_tasks),
                    ));
                    continue;
                };
                match event {
                    RuntimeEvent::Started => {
                        yield_timer = observer
                            .as_ref()
                            .and_then(|observer| observer_timer(observer, !content_items.is_empty()));
                    }
                    RuntimeEvent::ContentItem { leading_item, item, admitted_bytes } => {
                        content_items.extend(leading_item.into_iter().map(output_item));
                        content_items.push(output_item(item));
                        admitted_output_bytes =
                            admitted_output_bytes.saturating_add(admitted_bytes);
                        if matches!(observer.as_ref().map(|observer| observer.mode), Some(ObserveMode::Decision)) {
                            reset_decision_timer(&mut yield_timer);
                        }
                        if matches!(
                            observer.as_ref().map(|observer| observer.mode),
                            Some(ObserveMode::StateChange)
                        ) && yield_timer.is_none() {
                            // A tool result is commonly followed by cell completion in the
                            // same JavaScript turn. Give that terminal event a short chance
                            // to arrive so the owner can return one completed response instead
                            // of forcing another model turn solely to observe completion.
                            yield_timer = Some(Box::pin(tokio::time::sleep(
                                STATE_CHANGE_COMPLETION_GRACE,
                            )));
                        }
                    }
                    RuntimeEvent::YieldRequested => {
                        // An owner may be moving between observations (or
                        // steering may drop one). Retain the explicit boundary
                        // until delivery, including when the cell completes.
                        yield_timer = None;
                        let boundary = (content_items.len(), admitted_output_bytes);
                        let delivery = send_observer_event(
                            observer.take(),
                            CellEvent::ExplicitYield {
                                content_items: std::mem::take(&mut content_items),
                            },
                        );
                        pending_explicit_yield = delivery.is_err().then_some(boundary);
                        if pending_explicit_yield.is_none() {
                            output_admission.release_yield();
                        }
                        finish_yield_delivery(delivery, &mut content_items, &mut admitted_output_bytes, output_admission.as_ref());
                    }
                    RuntimeEvent::Notify { id, call_id, text } => {
                        spawn_notification(
                            &mut notification_tasks,
                            Arc::clone(&host),
                            NotificationInvocation { id, call_id, text },
                            runtime_tx.clone(),
                            notification_cancellation_token.child_token(),
                            task_failure_handler.clone(),
                        );
                    }
                    RuntimeEvent::ToolCall { id, causal_predecessors, name, kind, input, timeout_ms } => {
                        spawn_tool(
                            &mut tool_tasks,
                            Arc::clone(&host),
                            CellToolCall {
                                id,
                                causal_predecessors,
                                name: CellToolName {
                                    name: name.name,
                                    namespace: name.namespace,
                                },
                                kind: cell_tool_kind(kind),
                                input,
                                timeout: std::time::Duration::from_millis(timeout_ms),
                                buffered_output_bytes: admitted_output_bytes,
                                deadline: None,
                            },
                            runtime_tx.clone(),
                            tool_cancellation.child(tool_cancellation.token().child_token()),
                            task_failure_handler.clone(),
                        );
                    }
                    RuntimeEvent::NestedParentJoined { runtime_tool_call_id, suspended_at, resumed_at } => {
                        host.nested_parent_joined(&runtime_tool_call_id, suspended_at, resumed_at);
                    }
                    RuntimeEvent::Result { stored_value_writes, error_text, output_loss } => {
                        runtime_closed = true;
                        finalization = Some(drain(
                            RuntimeCompletion { writes: stored_value_writes, error_text, output_loss },
                            std::mem::take(&mut notification_tasks),
                            std::mem::take(&mut tool_tasks),
                        ));
                    }
                    RuntimeEvent::ThreadPanicked => {
                        runtime_failure_reported = true;
                    }
                }
            }
            task_result = notification_tasks.join_next(), if !notification_tasks.is_empty() => {
                if matches!(observer.as_ref().map(|observer| observer.mode), Some(ObserveMode::Decision)) {
                    reset_decision_timer(&mut yield_timer);
                }
                report_task_result(
                    task_result,
                    "notification",
                    task_failure_handler.as_ref(),
                );
            }
            task_result = tool_tasks.join_next(), if !tool_tasks.is_empty() => {
                if matches!(observer.as_ref().map(|observer| observer.mode), Some(ObserveMode::Decision)) {
                    reset_decision_timer(&mut yield_timer);
                }
                report_task_result(task_result, "tool", task_failure_handler.as_ref());
            }
        }
    }
    // Reject requests that arrive while asynchronous terminal cleanup runs.
    cell_state.tombstone();
    drop(command_rx.take());
    begin_termination(&runtime_terminate_handle, &tool_cancellation);
    finish_callbacks(
        &notification_cancellation_token,
        &tool_cancellation,
        &mut notification_tasks,
        &mut tool_tasks,
        CallbackCompletion::Cancel,
        task_failure_handler.as_ref(),
    )
    .await;
    let finalized = host.closed(&cell_state).await;
    cell_state.finalize_termination_receipt(finalized);
    cell_state.mark_closed();
}

fn send_observer_event(observer: Option<Observer>, event: CellEvent) -> Result<(), CellEvent> {
    let Some(observer) = observer else {
        return Err(event);
    };
    send_cell_event(observer.response_tx, event)
}

fn send_cell_event(
    response_tx: ObservationSender,
    event: CellEvent,
) -> Result<(), CellEvent> {
    match response_tx.send(Ok(CellResponse::Yield(event))) {
        Ok(()) => Ok(()),
        Err(Ok(CellResponse::Yield(event))) => Err(event),
        Err(_) => unreachable!("only the sent yield can be returned"),
    }
}

fn finish_yield_delivery(
    delivery: Result<(), CellEvent>,
    content_items: &mut Vec<OutputItem>,
    admitted_output_bytes: &mut usize,
    output_admission: &OutputAdmission,
) {
    match delivery {
        Ok(()) => output_admission.release(std::mem::take(admitted_output_bytes)),
        Err(
            CellEvent::Yielded {
                content_items: mut undelivered_items,
            }
            | CellEvent::ExplicitYield {
                content_items: mut undelivered_items,
            },
        ) => {
            undelivered_items.append(content_items);
            *content_items = undelivered_items;
        }
        Err(event) => panic!("yield delivery returned an unexpected event: {event:?}"),
    }
}

fn rejected_completion_content(event: Option<CellEvent>) -> Vec<OutputItem> {
    match event {
        Some(CellEvent::Completed { content_items, .. }) => content_items,
        None => Vec::new(),
        Some(event) => panic!("completion commit rejected an unexpected event: {event:?}"),
    }
}

fn finish_termination(
    cell_state: &CellState,
    observer_tx: Option<ObservationSender>,
    event: CellEvent,
) {
    if let Some(event) = cell_state.finish_termination(event)
        && let Some(observer_tx) = observer_tx
    {
        let _ = observer_tx.send(Ok(event));
    }
}

fn reset_decision_timer(timer: &mut Option<std::pin::Pin<Box<tokio::time::Sleep>>>) {
    let deadline = tokio::time::Instant::now() + DECISION_IDLE_TIMEOUT;
    match timer {
        Some(timer) => timer.as_mut().reset(deadline),
        None => *timer = Some(Box::pin(tokio::time::sleep_until(deadline))),
    }
}

fn observer_timer(
    observer: &Observer,
    has_buffered_output: bool,
) -> Option<std::pin::Pin<Box<tokio::time::Sleep>>> {
    match observer.mode {
        ObserveMode::YieldAfter(duration) => Some(Box::pin(tokio::time::sleep(duration))),
        ObserveMode::StateChange if has_buffered_output => {
            Some(Box::pin(tokio::time::sleep(STATE_CHANGE_COMPLETION_GRACE)))
        }
        ObserveMode::StateChange => None,
        ObserveMode::Decision => Some(Box::pin(tokio::time::sleep(DECISION_IDLE_TIMEOUT))),
    }
}

fn begin_termination(
    runtime_terminate_handle: &crate::runtime::RuntimeTerminationHandle,
    cancellation: &NestedCancellation,
) {
    cancellation.cancel_with(codex_code_mode_protocol::CancellationCause::RuntimeShutdown);
    let _ = runtime_terminate_handle.terminate_execution();
}

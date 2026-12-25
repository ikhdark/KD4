//! Owns the typed client through which a CLI surface drives an app-server in its own process.
//!
//! A worker task sits between the caller and the runtime. Command/event queues and
//! dispatched requests awaiting responses are each bounded by the configured channel
//! capacity. Excess requests receive a retryable `inFlightTaskCapacity` overload error
//! before dispatch. Cancelling a dispatched request's waiter does not cancel server-side
//! work or release its request ID/capacity; the response or shutdown does that.

mod command;
mod event_delivery;
mod in_process;
mod initialize;
mod thread_lifecycle;
mod typed_request;

use std::time::Duration;

pub use codex_app_server::in_process::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
pub use codex_app_server::in_process::InProcessServerEvent;
pub use codex_app_server::in_process::StateDbHandle;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::Result as JsonRpcResult;
pub use codex_exec_server::EnvironmentManager;
pub use codex_exec_server::ExecServerRuntimePaths;

pub use crate::in_process::InProcessAppServerClient;
pub use crate::in_process::InProcessAppServerRequestHandle;
pub use crate::in_process::InProcessClientStartArgs;
pub use crate::initialize::AppServerInitializeResponse;
pub use crate::initialize::format_runtime_warning;
use crate::initialize::initialize_params;
pub use crate::thread_lifecycle::ThreadLifecycleOverrides;
pub use crate::thread_lifecycle::thread_resume_params_from_config;
pub use crate::thread_lifecycle::thread_start_params_from_config;
pub use typed_request::TypedRequestError;
use typed_request::request_typed;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Raw app-server request result for typed in-process requests.
///
/// Even on the in-process path, successful responses still travel back through
/// the same JSON-RPC result envelope used by socket/stdio transports because
/// `MessageProcessor` continues to produce that shape internally.
pub type RequestResult = std::result::Result<JsonRpcResult, JSONRPCErrorError>;

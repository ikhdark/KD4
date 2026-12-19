//! Wire transports feed a shared ingress queue. Connection-specific routing and
//! delivery policy live in the app-server runtime, above these transport workers.

mod outgoing_message;
mod transport;

pub use outgoing_message::ConnectionId;
pub use outgoing_message::OutgoingError;
pub use outgoing_message::OutgoingMessage;
pub use outgoing_message::OutgoingResponse;
pub use outgoing_message::QueuedOutgoingMessage;
pub use transport::AppServerStartupLock;
pub use transport::AppServerTransport;
pub use transport::AppServerTransportParseError;
pub use transport::CHANNEL_CAPACITY;
pub use transport::ConnectionOrigin;
pub use transport::ControlReserveSender;
pub use transport::INGRESS_CAPACITY;
pub use transport::REMOTE_CONTROL_DISABLED_ENV_VAR;
pub use transport::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
pub use transport::REMOTE_PREVIEW_FIELD_BYTES;
pub use transport::RemoteControlDisabledByRequirements;
pub use transport::RemoteControlEnableError;
pub use transport::RemoteControlHandle;
pub use transport::RemoteControlPolicy;
pub use transport::RemoteControlStartConfig;
pub use transport::RemoteControlStartupMode;
pub use transport::RemoteControlUnavailable;
pub use transport::TransportEvent;
pub use transport::acquire_app_server_startup_lock;
pub use transport::app_server_control_socket_path;
pub use transport::app_server_startup_lock_path;
pub use transport::auth;
pub use transport::note_stdio_output_retirement;
pub use transport::preview_remote_notification;
pub use transport::prepare_control_socket_path;
pub use transport::remote_control_response_size_error;
pub use transport::observe_remote_response;
pub use transport::remote_control_retry_details;
pub use transport::remote_control_user_agent;
pub use transport::rpc_request_key_v1;
pub use transport::serialized_request_bytes_up_to;
pub use transport::start_control_socket_acceptor;
pub use transport::start_remote_control;
pub use transport::start_stdio_connection;
pub use transport::start_websocket_acceptor;
pub use transport::start_websocket_acceptor_with_local_addr;
pub use transport::take_remote_control_disabled_env;
pub use transport::validate_websocket_listener;

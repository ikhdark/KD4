//! Owns the diagnostic journal facts recorded for a socket.

use tokio_tungstenite::tungstenite;

pub(in crate::transport::remote_control) fn journal_ns(at: std::time::Instant) -> Option<u64> {
    u64::try_from(codex_protocol::timing::process_monotonic_ns_at(at)?).ok()
}

pub(super) fn observe_socket(generation: Option<uuid::Uuid>, kind: &str, mut facts: serde_json::Value) {
    if let Some(generation) = generation {
        facts["socket_generation"] = generation.to_string().into();
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }
}

pub(super) fn socket_failure_facts(error: &std::io::Error) -> serde_json::Value {
    let class = error.get_ref()
        .and_then(|source| source.downcast_ref::<tungstenite::Error>())
        .map(websocket_error_class);
    serde_json::json!({"io_error_kind": format!("{:?}", error.kind()), "websocket_error_class": class})
}

pub(super) fn websocket_error_class(error: &tungstenite::Error) -> &'static str {
    match error {
        tungstenite::Error::Io(_) => "io",
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => "closed",
        tungstenite::Error::Tls(_) => "tls",
        tungstenite::Error::Capacity(_) => "capacity",
        tungstenite::Error::Protocol(_) => "protocol",
        tungstenite::Error::WriteBufferFull(_) => "write_buffer_full",
        tungstenite::Error::Utf8(_) => "utf8",
        tungstenite::Error::Http(_) => "http",
        tungstenite::Error::HttpFormat(_) => "http_format",
        _ => "other",
    }
}

use codex_protocol::auth::AuthMode as CoreAuthMode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use strum_macros::Display;
use ts_rs::TS;

/// Stdio transport control frame, sent only after a negotiated connection is retired.
/// Parse it separately from application notifications and initialize again on the same pipes.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "method", content = "params")]
pub enum StdioConnectionRetiredNotification {
    #[serde(rename = "transport/stdioConnectionRetired")]
    Retired { reason: StdioConnectionRetiredReason },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum StdioConnectionRetiredReason {
    OutputBacklog,
    IngressSaturation,
}

/// Authentication mode for the Codex backend.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Display, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    /// ChatGPT OAuth managed by Codex (tokens persisted and refreshed by Codex).
    #[strum(serialize = "chatgpt")]
    Chatgpt,
}

impl From<CoreAuthMode> for AuthMode {
    fn from(value: CoreAuthMode) -> Self {
        match value {
            CoreAuthMode::Chatgpt => Self::Chatgpt,
        }
    }
}

impl From<AuthMode> for CoreAuthMode {
    fn from(value: AuthMode) -> Self {
        match value {
            AuthMode::Chatgpt => Self::Chatgpt,
        }
    }
}

macro_rules! experimental_method_entry {
    (#[experimental($reason:expr)] => $wire:literal) => {
        $wire
    };
    (#[experimental($reason:expr)]) => {
        $reason
    };
    ($($tt:tt)*) => {
        ""
    };
}

macro_rules! experimental_type_entry {
    (#[experimental($reason:expr)] $ty:ty) => {
        stringify!($ty)
    };
    ($ty:ty) => {
        ""
    };
}

// ServerRequest exposes a borrowed method(); the other envelopes retain
// method_name() for borrowed access and method() for an owned string.
macro_rules! rpc_accessors {
    (@borrowed $method:ident; $($variant:ident => $wire:literal),*) => {
        pub fn id(&self) -> &RequestId {
            match self {
                $(Self::$variant { request_id, .. } => request_id,)*
            }
        }

        /// Content-free registered wire method, without serializing params.
        pub fn $method(&self) -> &'static str {
            match self {
                $(Self::$variant { .. } => $wire,)*
            }
        }
    };
    ($($variant:ident => $wire:literal),*) => {
        rpc_accessors!(@borrowed method_name; $($variant => $wire),*);

        pub fn method(&self) -> String {
            self.method_name().to_string()
        }
    };
}

macro_rules! response_ts_export {
    ($export:ident; $($response:ty),*) => {
        pub fn $export(
            out_dir: &::std::path::Path,
        ) -> ::std::result::Result<(), ::ts_rs::ExportError> {
            let config = ::ts_rs::Config::from_env().with_out_dir(out_dir).with_large_int("number");
            $(
                <$response as ::ts_rs::TS>::export_all(&config)?;
            )*
            Ok(())
        }
    };
}

mod client_requests;
mod fuzzy_file_search;
mod notifications;
mod server_requests;

pub use client_requests::*;
pub use fuzzy_file_search::*;
pub use notifications::*;
pub use server_requests::*;

fn decode_jsonrpc_params<T: serde::de::DeserializeOwned>(
    params: Option<serde_json::Value>,
) -> serde_json::Result<T> {
    // JSON-RPC permits `params` to be omitted. Deserialize an omitted value as
    // JSON null so request definitions using `Option<_>` or `()` can accept
    // their parameterless wire form while required parameter structs still
    // reject it through their normal type validation.
    match params {
        // Derived struct visitors also accept positional sequences. These
        // methods only define named arguments, never positional bindings.
        Some(serde_json::Value::Array(_)) => Err(serde::de::Error::custom(
            "expected named parameters, not a positional array",
        )),
        // Clients such as Codex Desktop also send `{}` to parameterless methods,
        // which serde's derived tagged-enum decoding accepts as unit. Keep that
        // form working; parameter structs still decode `{}` or keep its error.
        Some(serde_json::Value::Object(map)) if map.is_empty() => {
            serde_json::from_value(serde_json::Value::Object(map))
                .or_else(|err| serde_json::from_value(serde_json::Value::Null).map_err(|_| err))
        }
        params => serde_json::from_value(params.unwrap_or(serde_json::Value::Null)),
    }
}

//! We do not do true JSON-RPC 2.0, as we neither send nor expect the
//! "jsonrpc": "2.0" field.

mod error_codes;
mod overload;
mod request_id;

use codex_protocol::protocol::W3cTraceContext;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::fmt;
use ts_rs::TS;
pub use error_codes::INTERNAL_ERROR_CODE;
pub use error_codes::INVALID_PARAMS_ERROR_CODE;
pub use error_codes::INVALID_REQUEST_ERROR_CODE;
pub use error_codes::METHOD_NOT_FOUND_ERROR_CODE;
pub use overload::OVERLOADED_ERROR_CODE;
pub use overload::OverloadErrorData;
pub use overload::OverloadReason;
pub use overload::SERVER_OVERLOADED_RETRY;
pub use overload::overloaded_error;
pub(crate) use request_id::MAX_JAVASCRIPT_SAFE_INTEGER;
pub use request_id::RequestId;

pub type Result = serde_json::Value;

/// Refers to any valid JSON-RPC object that can be decoded off the wire, or encoded to be sent.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
#[serde(untagged)]
pub enum JSONRPCMessage {
    #[ts(as = "RpcRequestShape")]
    Request(JSONRPCRequest),
    #[ts(as = "RpcNotificationShape")]
    Notification(JSONRPCNotification),
    #[ts(as = "RpcResponseShape")]
    Response(JSONRPCResponse),
    #[ts(as = "RpcErrorShape")]
    Error(JSONRPCError),
}

// TypeScript projection of reserved-field exclusions already enforced by the
// decoder and JSON Schema. The index retains unrelated JSON extension fields.
#[derive(TS)]
pub struct RpcRequestShape {
    #[ts(flatten)]
    pub request: JSONRPCRequest,
    #[ts(optional, type = "never")]
    pub result: Option<()>,
    #[ts(optional, type = "never")]
    pub error: Option<()>,
    #[ts(flatten)]
    pub extensions: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(TS)]
pub struct RpcNotificationShape {
    #[ts(flatten)]
    pub notification: JSONRPCNotification,
    #[ts(optional, type = "never")]
    pub id: Option<()>,
    #[ts(optional, type = "never")]
    pub result: Option<()>,
    #[ts(optional, type = "never")]
    pub error: Option<()>,
    #[ts(flatten)]
    pub extensions: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(TS)]
pub struct RpcResponseShape {
    #[ts(flatten)]
    pub response: JSONRPCResponse,
    #[ts(optional, type = "never")]
    pub method: Option<()>,
    #[ts(optional, type = "never")]
    pub error: Option<()>,
    #[ts(flatten)]
    pub extensions: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(TS)]
pub struct RpcErrorShape {
    #[ts(flatten)]
    pub error: JSONRPCError,
    #[ts(optional, type = "never")]
    pub method: Option<()>,
    #[ts(optional, type = "never")]
    pub result: Option<()>,
    #[ts(flatten)]
    pub extensions: std::collections::HashMap<String, serde_json::Value>,
}

/// The reserved top-level fields that an envelope must not carry. The JSON
/// exports and the typed TypeScript unions both follow this list.
pub fn rpc_envelope_forbidden_fields(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "JSONRPCRequest" | "ClientRequest" | "ServerRequest" => &["result", "error"],
        "JSONRPCNotification" | "ClientNotification" | "ServerNotification" => {
            &["id", "result", "error"]
        }
        "JSONRPCResponse" => &["method", "error"],
        "JSONRPCError" => &["method", "result"],
        _ => return None,
    })
}

/// The same reserved-field rule is used by the union and standalone exports.
pub fn rpc_envelope_exclusion(name: &str) -> Option<serde_json::Value> {
    let conflicting_fields = rpc_envelope_forbidden_fields(name)?
        .iter()
        .map(|field| serde_json::json!({"required": [field]}))
        .collect::<Vec<_>>();
    Some(serde_json::json!({"anyOf": conflicting_fields}))
}

impl JsonSchema for JSONRPCMessage {
    fn schema_name() -> String {
        "JSONRPCMessage".into()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        // Presence, not the decoded value, selects the runtime envelope. Only
        // reserved fields are exclusive; unrelated extension fields stay legal.
        fn branch<T: JsonSchema>(
            generator: &mut schemars::r#gen::SchemaGenerator,
        ) -> serde_json::Value {
            let shape = generator.subschema_for::<T>();
            match rpc_envelope_exclusion(&T::schema_name()) {
                Some(exclusion) => serde_json::json!({"allOf": [shape, {"not": exclusion}]}),
                None => serde_json::json!(shape),
            }
        }

        let branches = [
            branch::<JSONRPCRequest>(generator),
            branch::<JSONRPCNotification>(generator),
            branch::<JSONRPCResponse>(generator),
            branch::<JSONRPCError>(generator),
        ];
        // Statically valid; `expect_used` is denied in library code.
        serde_json::from_value(serde_json::json!({
            "description": "Refers to any valid JSON-RPC object that can be decoded off the wire, or encoded to be sent.",
            "anyOf": branches,
        })).unwrap_or(schemars::schema::Schema::Bool(true))
    }
}

impl<'de> Deserialize<'de> for JSONRPCMessage {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(EnvelopeVisitor::Any)
    }
}

enum EnvelopeVisitor {
    Any,
    Request,
    Notification,
    Response,
    Error,
}

// Require an object without first materializing a Value, so duplicate
// fields are still detected by the typed struct visitor.
struct NamedObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NamedObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = NamedObject<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with named fields")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(NamedObject)
            }
        }
        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

impl<'de> serde::de::Visitor<'de> for EnvelopeVisitor {
    type Value = JSONRPCMessage;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an RPC object with exclusive reserved fields")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        use serde::de::Error;
        let (mut id, mut method, mut params, mut result, mut error) = (None, None, None, None, None);
        let mut raw_trace = None;
        let mut typed_trace = None;
        let mut seen = 0_u8;
        while let Some(key) = map.next_key::<String>()? {
            // The four discriminants are reserved for every target. Optional
            // payload fields absent from a standalone type remain extensions.
            let bit = match key.as_str() {
                "id" => 1,
                "method" => 2,
                "params" if !matches!(self, Self::Response | Self::Error) => 4,
                "trace" if matches!(self, Self::Any | Self::Request) => 8,
                "result" => 16,
                "error" => 32,
                _ => 0,
            };
            if bit != 0 && seen & bit != 0 {
                return Err(A::Error::custom(format!("duplicate RPC field: {key}")));
            }
            seen |= bit;
            match key.as_str() {
                "id" => id = Some(map.next_value::<RequestId>()?),
                "method" => method = Some(map.next_value::<String>()?),
                "params" if bit != 0 => params = map.next_value::<Option<serde_json::Value>>()?,
                "trace" if matches!(self, Self::Request) => {
                    typed_trace = map.next_value::<Option<NamedObject<W3cTraceContext>>>()?.map(|value| value.0);
                }
                "trace" if bit != 0 => {
                    // The union interprets the trace only after selecting a request.
                    raw_trace = map.next_value::<Option<serde_json::Value>>()?;
                }
                "result" => result = Some(map.next_value::<serde_json::Value>()?),
                "error" => error = Some(map.next_value::<NamedObject<JSONRPCErrorError>>()?.0),
                _ => {
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
            }
        }
        match (method, id, result, error) {
            (Some(method), Some(id), None, None) => Ok(JSONRPCMessage::Request(JSONRPCRequest {
                id,
                method,
                params,
                trace: match raw_trace {
                    Some(trace) => Some(serde_json::from_value::<NamedObject<W3cTraceContext>>(trace).map_err(A::Error::custom)?.0),
                    None => typed_trace,
                },
            })),
            (Some(method), None, None, None) => {
                Ok(JSONRPCMessage::Notification(JSONRPCNotification { method, params }))
            }
            (None, Some(id), Some(result), None) => {
                Ok(JSONRPCMessage::Response(JSONRPCResponse { id, result }))
            }
            (None, Some(id), None, Some(error)) => {
                Ok(JSONRPCMessage::Error(JSONRPCError { id, error }))
            }
            _ => Err(A::Error::custom("invalid or conflicting RPC envelope fields")),
        }
    }
}

macro_rules! deserialize_rpc_variant {
    ($type:ident, $variant:ident) => {
        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                match deserializer.deserialize_map(EnvelopeVisitor::$variant)? {
                    JSONRPCMessage::$variant(value) => Ok(value),
                    _ => Err(serde::de::Error::custom(concat!(
                        "expected a ",
                        stringify!($type),
                        " envelope"
                    ))),
                }
            }
        }
    };
}

/// A request that expects a response.
#[derive(Clone, PartialEq, Serialize, JsonSchema, TS)]
pub struct JSONRPCRequest {
    pub id: RequestId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub params: Option<serde_json::Value>,
    /// Optional W3C Trace Context for distributed tracing. The tracing adapter
    /// ignores invalid parent context without rejecting the RPC request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub trace: Option<W3cTraceContext>,
}

deserialize_rpc_variant!(JSONRPCRequest, Request);

/// A notification which does not expect a response.
#[derive(Clone, PartialEq, Serialize, JsonSchema, TS)]
pub struct JSONRPCNotification {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub params: Option<serde_json::Value>,
}

deserialize_rpc_variant!(JSONRPCNotification, Notification);

/// A successful (non-error) response to a request.
#[derive(Clone, PartialEq, Serialize, JsonSchema, TS)]
pub struct JSONRPCResponse {
    pub id: RequestId,
    pub result: Result,
}

deserialize_rpc_variant!(JSONRPCResponse, Response);

/// A response to a request that indicates an error occurred.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema, TS)]
pub struct JSONRPCError {
    pub error: JSONRPCErrorError,
    pub id: RequestId,
}

deserialize_rpc_variant!(JSONRPCError, Error);

#[derive(Clone, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct JSONRPCErrorError {
    pub code: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub data: Option<serde_json::Value>,
    pub message: String,
}

// Opaque wire payloads can contain credentials even when typed values redact Debug.
impl fmt::Debug for JSONRPCRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JSONRPCRequest").field("id", &self.id).field("method", &self.method)
            .field("params", &self.params.as_ref().map(|_| "[REDACTED]")).finish_non_exhaustive()
    }
}

impl fmt::Debug for JSONRPCNotification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JSONRPCNotification").field("method", &self.method)
            .field("params", &self.params.as_ref().map(|_| "[REDACTED]")).finish()
    }
}

impl fmt::Debug for JSONRPCResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JSONRPCResponse").field("id", &self.id).field("result", &"[REDACTED]").finish()
    }
}

impl fmt::Debug for JSONRPCErrorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JSONRPCErrorError").field("code", &self.code)
            .field("message", &"[REDACTED]")
            .field("data", &self.data.as_ref().map(|_| "[REDACTED]")).finish()
    }
}

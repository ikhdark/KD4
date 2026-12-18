macro_rules! experimental_reason_expr {
    // If a request variant is explicitly marked experimental, that reason wins.
    (variant $variant:ident, #[experimental($reason:expr)] $params:ident $(, $inspect_params:tt)?) => {
        Some($reason)
    };
    // `inspect_params: true` is used when a method is mostly stable but needs
    // field-level gating from its params type (for example, ThreadStart).
    (variant $variant:ident, $params:ident, true) => {
        crate::experimental_api::ExperimentalApi::experimental_reason($params)
    };
    (variant $variant:ident, $params:ident $(, $inspect_params:tt)?) => {
        None
    };
}

macro_rules! serialization_scope_expr {
    ($actual_params:ident, None) => {
        None
    };
    ($actual_params:ident, global($key:literal)) => {
        Some(ClientRequestSerializationScope::Global($key))
    };
    ($actual_params:ident, global_shared_read($key:literal)) => {
        Some(ClientRequestSerializationScope::GlobalSharedRead($key))
    };
    // A read that also requests a mutation (`bool` or `Option<bool>` flag) keeps
    // exclusive access; otherwise it shares the key with other reads and still
    // queues FIFO against writers.
    ($actual_params:ident, global_shared_read_unless($key:literal, $params:ident . $field:ident)) => {
        if Option::<bool>::from($actual_params.$field).unwrap_or(false) {
            Some(ClientRequestSerializationScope::Global($key))
        } else {
            Some(ClientRequestSerializationScope::GlobalSharedRead($key))
        }
    };
    ($actual_params:ident, thread_id($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::Thread {
            thread_id: $actual_params.$field.clone(),
        })
    };
    ($actual_params:ident, thread_control_id($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::ThreadControl {
            thread_id: $actual_params.$field.clone(),
        })
    };
    ($actual_params:ident, optional_thread_id($params:ident . $field:ident)) => {
        $actual_params
            .$field
            .clone()
            .map(|thread_id| ClientRequestSerializationScope::Thread { thread_id })
    };
    ($actual_params:ident, rollout_source($params:ident . $thread_field:ident, $params2:ident . $path_field:ident)) => {
        if let Some(path) = $actual_params.$path_field.clone() {
            Some(ClientRequestSerializationScope::ThreadPath { path })
        } else {
            Some(ClientRequestSerializationScope::Thread {
                thread_id: $actual_params.$thread_field.clone(),
            })
        }
    };
    ($actual_params:ident, resume_source($params:ident . $thread_field:ident, $params2:ident . $path_field:ident, $params3:ident . $history_field:ident)) => {
        if $actual_params.$history_field.is_some() {
            serialization_scope_expr!($actual_params, thread_id($params.$thread_field))
        } else {
            serialization_scope_expr!($actual_params, rollout_source($params.$thread_field, $params2.$path_field))
        }
    };
    ($actual_params:ident, optional_command_process_id($params:ident . $field:ident)) => {
        $actual_params
            .$field
            .clone()
            .map(|process_id| ClientRequestSerializationScope::CommandExecProcess { process_id })
    };
    ($actual_params:ident, command_process_id($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::CommandExecProcess {
            process_id: $actual_params.$field.clone(),
        })
    };
    ($actual_params:ident, process_handle($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::Process {
            process_handle: $actual_params.$field.clone(),
        })
    };
    ($actual_params:ident, fuzzy_session_id($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::FuzzyFileSearchSession {
            session_id: $actual_params.$field.clone(),
        })
    };
    ($actual_params:ident, fs_watch_id($params:ident . $field:ident)) => {
        Some(ClientRequestSerializationScope::FsWatch {
            watch_id: $actual_params.$field.clone(),
        })
    };
}

macro_rules! encode_client_request_params {
    ($params:ident;) => {
        serde_json::to_value($params).map(Some)
    };
    (
        $params:ident;
        #[serde(skip_serializing_if = "Option::is_none")]
        $($remaining:tt)*
    ) => {
        if $params.is_none() {
            Ok(None)
        } else {
            serde_json::to_value($params).map(Some)
        }
    };
    ($params:ident; #[$other:meta] $($remaining:tt)*) => {
        encode_client_request_params!($params; $($remaining)*)
    };
}

/// Generates an `enum ClientRequest` where each variant is a request that the
/// client can send to the server. Each variant has associated `params` and
/// `response` types. Also generates a `export_client_responses()` function to
/// export all response types to TypeScript.
macro_rules! client_request_definitions {
    (
        $(
            $(#[experimental($reason:expr)])?
            $(#[doc = $variant_doc:literal])*
            $variant:ident => $wire:literal {
                params: $(#[$($params_meta:tt)*])* $params:ty,
                $(inspect_params: $inspect_params:tt,)?
                serialization: $serialization:ident $( ( $($serialization_args:tt)* ) )?,
                $(manual_payload_conversion: $manual_payload_conversion:ident,)?
                response: $response:ty,
            }
        ),* $(,)?
    ) => {
        /// Request from the client to the server.
        #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
        #[serde(tag = "method", rename_all = "camelCase")]
        pub enum ClientRequest {
            $(
                $(#[doc = $variant_doc])*
                #[serde(rename = $wire)]
                #[ts(rename = $wire)]
                $variant {
                    #[serde(rename = "id")]
                    request_id: RequestId,
                    $(#[$($params_meta)*])*
                    params: $params,
                },
            )*
        }

        impl ClientRequest {
            /// Return the registered canonical category without reading parameters.
            pub fn canonical_method_name(method: &str) -> Option<&'static str> {
                match method {
                    $($wire => Some($wire),)*
                    _ => None,
                }
            }

            /// Keep method membership separate from parameter decoding without
            /// interpreting serde's diagnostic text.
            pub fn decode_jsonrpc(request: JSONRPCRequest) -> Result<Self, ClientRequestDecodeError> {
                match request.method.as_str() {
                    $(
                        $wire => Self::try_from(request).map_err(|source| {
                            ClientRequestDecodeError::InvalidParams { method: $wire, source }
                        }),
                    )*
                    _ => Err(ClientRequestDecodeError::UnknownMethod(request.method)),
                }
            }

            pub fn id(&self) -> &RequestId {
                match self {
                    $(Self::$variant { request_id, .. } => request_id,)*
                }
            }

            pub fn method_name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $wire,)*
                }
            }

            pub fn method(&self) -> String {
                self.method_name().to_string()
            }

            pub fn is_control(&self) -> bool {
                client_request_is_control(self.method_name())
            }

            pub fn serialization_scope(&self) -> Option<ClientRequestSerializationScope> {
                match self {
                    $(
                        Self::$variant { params, .. } => {
                            let _ = params;
                            serialization_scope_expr!(
                                params, $serialization $( ( $($serialization_args)* ) )?
                            )
                        }
                    )*
                }
            }
        }

        impl TryFrom<JSONRPCRequest> for ClientRequest {
            type Error = serde_json::Error;

            fn try_from(value: JSONRPCRequest) -> Result<Self, Self::Error> {
                let JSONRPCRequest {
                    id: request_id,
                    method,
                    mut params,
                    trace: _,
                } = value;

                normalize_desktop_params(&method, &mut params)?;
                match method.as_str() {
                    $(
                        $wire => Ok(Self::$variant {
                            request_id,
                            params: decode_jsonrpc_params(params)?,
                        }),
                    )*
                    _ => Err(<serde_json::Error as serde::de::Error>::unknown_variant(
                        &method,
                        &[$($wire),*],
                    )),
                }
            }
        }

        impl TryFrom<ClientRequest> for JSONRPCRequest {
            type Error = serde_json::Error;

            fn try_from(value: ClientRequest) -> Result<Self, Self::Error> {
                match value {
                    $(
                        ClientRequest::$variant { request_id, params } => Ok(Self {
                            id: request_id,
                            method: $wire.to_string(),
                            params: encode_client_request_params!(
                                params;
                                $(#[$($params_meta)*])*
                            )?,
                            trace: None,
                        }),
                    )*
                }
            }
        }

        /// Typed response from the server to the client.
        #[derive(Serialize, Deserialize, Debug, Clone)]
        #[allow(clippy::large_enum_variant)]
        #[serde(tag = "method", rename_all = "camelCase")]
        pub enum ClientResponse {
            $(
                $(#[doc = $variant_doc])*
                #[serde(rename = $wire)]
                $variant {
                    #[serde(rename = "id")]
                    request_id: RequestId,
                    response: $response,
                },
            )*
        }

        impl ClientResponse {
            pub fn id(&self) -> &RequestId {
                match self {
                    $(Self::$variant { request_id, .. } => request_id,)*
                }
            }

            pub fn method_name(&self) -> &'static str {
                match self {
                    $(Self::$variant { .. } => $wire,)*
                }
            }

            pub fn method(&self) -> String {
                self.method_name().to_string()
            }

            pub fn into_jsonrpc_parts(
                self,
            ) -> std::result::Result<(RequestId, crate::Result), serde_json::Error> {
                match self {
                    $(
                        Self::$variant { request_id, response } => {
                            serde_json::to_value(response).map(|result| (request_id, result))
                        }
                    )*
                }
            }
        }

        #[derive(Debug, Clone)]
        #[allow(clippy::large_enum_variant)]
        pub enum ClientResponsePayload {
            $( $variant($response), )*
        }

        impl ClientResponsePayload {
            pub fn into_jsonrpc_parts_and_payload(
                self,
                request_id: RequestId,
            ) -> std::result::Result<
                (RequestId, crate::Result, Option<ClientResponsePayload>),
                serde_json::Error,
            > {
                match self {
                    $(
                        Self::$variant(response) => {
                            let result = serde_json::to_value(&response)?;
                            Ok((request_id, result, Some(Self::$variant(response))))
                        }
                    )*
                }
            }

            /// Project a wire reply without redacting the authoritative payload used for analytics.
            pub fn into_projected_jsonrpc_parts(
                self,
                request_id: RequestId,
                experimental_api_enabled: bool,
            ) -> std::result::Result<(RequestId, crate::Result, Option<Self>), serde_json::Error> {
                let (id, mut value, response) = self.into_jsonrpc_parts_and_payload(request_id)?;
                if !experimental_api_enabled
                    && let Some(response) = &response
                {
                    response.strip_experimental_output_fields(&mut value);
                }
                Ok((id, value, response))
            }

            pub fn into_client_response(self, request_id: RequestId) -> Option<ClientResponse> {
                match self {
                    $(
                        Self::$variant(response) => {
                            Some(ClientResponse::$variant {
                                request_id,
                                response,
                            })
                        }
                    )*
                }
            }

            pub fn into_jsonrpc_parts(
                self,
                request_id: RequestId,
            ) -> std::result::Result<(RequestId, crate::Result), serde_json::Error> {
                self.to_jsonrpc_parts(request_id)
            }

            pub fn to_jsonrpc_parts(
                &self,
                request_id: RequestId,
            ) -> std::result::Result<(RequestId, crate::Result), serde_json::Error> {
                match self {
                    $(
                        Self::$variant(response) => {
                            serde_json::to_value(response).map(|result| (request_id, result))
                        }
                    )*
                }
            }
        }

        $(
            client_response_payload_from_impl!(
                $variant,
                $response
                $(, $manual_payload_conversion)?
            );
        )*

        impl crate::experimental_api::ExperimentalApi for ClientRequest {
            fn experimental_reason(&self) -> Option<&'static str> {
                match self {
                    $(
                        Self::$variant { params: _params, .. } => {
                            experimental_reason_expr!(
                                variant $variant,
                                $(#[experimental($reason)])?
                                _params
                                $(, $inspect_params)?
                            )
                        }
                    )*
                }
            }
        }

        #[doc(hidden)]
        pub const EXPERIMENTAL_CLIENT_METHODS: &[&str] = &[
            $(
                experimental_method_entry!($(#[experimental($reason)])? => $wire),
            )*
        ];
        #[doc(hidden)]
        pub const EXPERIMENTAL_CLIENT_METHOD_PARAM_TYPES: &[&str] = &[
            $(
                experimental_type_entry!($(#[experimental($reason)])? $params),
            )*
        ];
        #[doc(hidden)]
        pub const EXPERIMENTAL_CLIENT_METHOD_RESPONSE_TYPES: &[&str] = &[
            $(
                experimental_type_entry!($(#[experimental($reason)])? $response),
            )*
        ];

        pub fn export_client_responses(
            out_dir: &::std::path::Path,
        ) -> ::std::result::Result<(), ::ts_rs::ExportError> {
            let config = ::ts_rs::Config::from_env().with_out_dir(out_dir).with_large_int("number");
            $(
                <$response as ::ts_rs::TS>::export_all(&config)?;
            )*
            Ok(())
        }

        #[doc(hidden)]
        pub fn export_client_response_schemas() -> ::anyhow::Result<Vec<RawSchemaEntry>> {
            export_selected_client_response_schemas(|_| true)
        }

        #[doc(hidden)]
        pub fn export_selected_client_response_schemas(
            mut include: impl FnMut(&'static str) -> bool,
        ) -> ::anyhow::Result<Vec<RawSchemaEntry>> {
            let mut schemas = Vec::new();
            $(
                if include(stringify!($response)) {
                    schemas.push(generate_raw_json_schema::<$response>(stringify!($response))?);
                }
            )*
            Ok(schemas)
        }

        #[doc(hidden)]
        pub fn export_client_param_schemas() -> ::anyhow::Result<Vec<RawSchemaEntry>> {
            export_selected_client_param_schemas(|_| true)
        }

        #[doc(hidden)]
        pub fn export_selected_client_param_schemas(
            mut include: impl FnMut(&'static str) -> bool,
        ) -> ::anyhow::Result<Vec<RawSchemaEntry>> {
            let mut schemas = Vec::new();
            $(
                if include(stringify!($params)) {
                    schemas.push(generate_raw_json_schema::<$params>(stringify!($params))?);
                }
            )*
            Ok(schemas)
        }
    };
}

macro_rules! client_response_payload_from_impl {
    ($variant:ident, $response:ty) => {
        impl From<$response> for ClientResponsePayload {
            fn from(response: $response) -> Self {
                Self::$variant(response)
            }
        }
    };
    ($variant:ident, $response:ty, manual) => {};
}

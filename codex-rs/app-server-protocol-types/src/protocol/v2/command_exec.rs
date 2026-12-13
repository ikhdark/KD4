use codex_experimental_api_macros::ExperimentalApi;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::InstanceType;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use serde::Deserialize;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use ts_rs::TS;

use super::PtyTerminalSize;

/// PTY size in character cells for `command/exec` PTY sessions.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(transparent)]
#[ts(export_to = "v2/")]
pub struct CommandExecTerminalSize(pub PtyTerminalSize);

impl CommandExecTerminalSize {
    pub const fn new(rows: u16, cols: u16) -> Self {
        Self(PtyTerminalSize { rows, cols })
    }

    pub const fn into_inner(self) -> PtyTerminalSize {
        self.0
    }
}

// Derive the base JSON shape from the same fields, rather than shadowing the
// wire types, defaults and descriptions in the conditional schema below.
macro_rules! command_exec_params {
    ($(#[$meta:meta])* $vis:vis struct $name:ident $(, ts = $ts:ident)? $(, schema = $schema:ident)?) => {
        /// Run a standalone command without creating a thread or turn. KD4 launches
        /// directly without sandbox isolation and rejects unsupported permission profiles.
        ///
        /// A successful response follows exit and any `command/exec/outputDelta`
        /// notifications. Append `stdoutBase64` and `stderrBase64` suffixes when
        /// present; use the capture fields to check completeness. An RPC error
        /// with `data.kind = process_exit_unconfirmed` can precede exit. Cleanup
        /// is pending; do not repeat the command.
        $(#[$meta])*
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        $vis struct $name {
            /// Command argv vector. Empty arrays are rejected.
            $(#[$schema(length(min = 1))])?
            pub command: Vec<String>,
            /// Optional client-supplied, connection-scoped process id.
            /// Must be at most 8192 UTF-8 bytes.
            ///
            /// Required for `tty`, `streamStdin`, `streamStdoutStderr`, `disableTimeout`,
            /// and follow-up `command/exec/write`, `command/exec/resize`, and
            /// `command/exec/terminate` calls. When omitted, buffered execution gets an
            /// internal id that is not exposed to the client.
            $(#[$ts(optional = nullable)])?
            pub process_id: Option<String>,
            /// Enable PTY mode.
            ///
            /// This implies `streamStdin` and `streamStdoutStderr`.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub tty: bool,
            /// Allow follow-up `command/exec/write` requests to write stdin bytes.
            ///
            /// Requires a client-supplied `processId`.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub stream_stdin: bool,
            /// Stream stdout/stderr via `command/exec/outputDelta` notifications.
            ///
            /// Streamed bytes are not duplicated into the final response and require a
            /// client-supplied `processId`. Do not suppress these notifications:
            /// filtered deltas are not replayed in the final response.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub stream_stdout_stderr: bool,
            /// Optional per-stream stdout/stderr capture cap in bytes.
            ///
            /// When omitted, the server default applies. Cannot be combined with
            /// `disableOutputCap`.
            $(#[$ts(type = "number | null")])?
            $(#[$ts(optional = nullable)])?
            pub output_bytes_cap: Option<usize>,
            /// Disable stdout/stderr capture truncation for this request.
            ///
            /// Cannot be combined with `outputBytesCap`.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub disable_output_cap: bool,
            /// Disable the timeout entirely for this request.
            ///
            /// Requires a client-supplied `processId` so the command can be terminated.
            /// Cannot be combined with `timeoutMs`.
            #[serde(default, skip_serializing_if = "std::ops::Not::not")]
            pub disable_timeout: bool,
            /// Optional timeout in milliseconds.
            ///
            /// When omitted, the server default applies. Cannot be combined with
            /// `disableTimeout`.
            $(#[$ts(type = "number | null")])?
            $(#[$ts(optional = nullable)])?
            $(#[$schema(range(min = 0))])?
            pub timeout_ms: Option<i64>,
            /// Optional working directory. Defaults to the server cwd.
            $(#[$ts(optional = nullable)])?
            pub cwd: Option<PathBuf>,
            /// Optional environment overrides merged into the server-computed
            /// environment.
            ///
            /// Matching names override inherited values. Set a key to `null` to unset
            /// an inherited variable.
            $(#[$ts(optional = nullable)])?
            pub env: Option<HashMap<String, Option<String>>>,
            /// Optional initial PTY size in character cells. Only valid when `tty` is
            /// true.
            $(#[$ts(optional = nullable)])?
            pub size: Option<CommandExecTerminalSize>,
            /// Named permissions profile for this command. When omitted, use the configured default.
            $(#[$ts(optional = nullable)])?
            pub permissions: Option<String>,
        }
    };
}

command_exec_params! {
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, TS, ExperimentalApi)]
    #[ts(export_to = "v2/")]
    pub struct CommandExecParams, ts = ts
}

command_exec_params! {
    #[derive(JsonSchema)]
    #[schemars(rename = "CommandExecParams")]
    #[allow(dead_code)]
    struct CommandExecParamsSchema, schema = schemars
}

impl JsonSchema for CommandExecParams {
    fn schema_name() -> String {
        CommandExecParamsSchema::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        CommandExecParamsSchema::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = CommandExecParamsSchema::json_schema(generator).into_object();
        // Serde gives omitted flags the value false and maps both missing and
        // null option fields to None. Test presence and the value separately.
        let enabled = |name| {
            command_exec_property(
                name,
                SchemaObject {
                    const_value: Some(serde_json::Value::Bool(true)),
                    ..Default::default()
                }
                .into(),
            )
        };
        let supplied = |name| {
            command_exec_property(
                name,
                negated_schema(
                    SchemaObject {
                        instance_type: Some(InstanceType::Null.into()),
                        ..Default::default()
                    }
                    .into(),
                ),
            )
        };
        let mut requires_process_id = SchemaObject::default();
        requires_process_id.subschemas().any_of = Some(
            ["tty", "streamStdin", "streamStdoutStderr", "disableTimeout"]
                .into_iter()
                .map(enabled)
                .collect(),
        );
        schema.subschemas().all_of = Some(
            [
                (requires_process_id.into(), supplied("processId")),
                (
                    enabled("disableTimeout"),
                    negated_schema(supplied("timeoutMs")),
                ),
                (
                    enabled("disableOutputCap"),
                    negated_schema(supplied("outputBytesCap")),
                ),
                (supplied("size"), enabled("tty")),
            ]
            .into_iter()
            .map(|(condition, requirement)| {
                let mut rule = SchemaObject::default();
                let subschemas = rule.subschemas();
                subschemas.if_schema = Some(Box::new(condition));
                subschemas.then_schema = Some(Box::new(requirement));
                rule.into()
            })
            .collect(),
        );
        schema.into()
    }
}

fn command_exec_property(name: &str, predicate: Schema) -> Schema {
    let mut schema = SchemaObject::default();
    let object = schema.object();
    object.required.insert(name.to_owned());
    object.properties.insert(name.to_owned(), predicate);
    schema.into()
}

fn negated_schema(schema: Schema) -> Schema {
    let mut negated = SchemaObject::default();
    negated.subschemas().not = Some(Box::new(schema));
    negated.into()
}

/// The process and command writers share the PTY owner's 4 MiB decoded limit.
pub(super) struct StdinDeltaBase64;

impl JsonSchema for StdinDeltaBase64 {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "StdinDeltaBase64".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        super::fs::bounded_base64_schema(generator, 4 * 1024 * 1024)
    }
}

/// Schema-only representation of bytes encoded by base64's STANDARD engine.
pub(super) struct ExactOutputBase64;

impl JsonSchema for ExactOutputBase64 {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "ExactOutputBase64".to_owned()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut schema = String::json_schema(generator).into_object();
        // Spell out the quartet so V8 compiles the greedy loop as fixed-width
        // text without pushing a stack frame per iteration. A nested {4}
        // exceeded the regexp stack on valid multi-megabyte payloads.
        // The optional tail requires zero unused bits; empty bytes encode as "".
        schema.string().pattern = Some(
            concat!(
                "^(?:[A-Za-z0-9+/][A-Za-z0-9+/][A-Za-z0-9+/][A-Za-z0-9+/])*",
                "(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$",
            )
            .to_owned(),
        );

        // Some regex engines let $ match before a final newline. Exclude every
        // non-alphabet character explicitly without requiring regex lookaround.
        // The string type on the negated schema keeps Option's null valid.
        let mut invalid_characters = String::json_schema(generator).into_object();
        invalid_characters.string().pattern = Some("[^A-Za-z0-9+/=]".to_owned());
        schema.subschemas().not = Some(Box::new(invalid_characters.into()));
        schema.into()
    }
}

/// Per-stream capture facts, independent of the root process exit status.
/// Complete capture requires `reachedEof` and neither limit flag. A closed
/// producer without EOF can indicate read failure or forced reader shutdown.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ProcessOutputCaptureState {
    pub reached_eof: bool,
    pub cap_reached: bool,
    pub drain_timed_out: bool,
}

/// Final buffered result for `command/exec`. Capture describes the process
/// streams, not client receipt. Deltas filtered by `optOutNotificationMethods`
/// are not included in the buffered suffix.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecResponse {
    /// Process exit code, or 124 on timeout. An exit code of 124 alone does not prove timeout.
    pub exit_code: i32,
    /// Buffered stdout capture.
    ///
    /// When streaming, contains only the suffix not handed off for delta delivery.
    pub stdout: String,
    /// Buffered stderr capture.
    ///
    /// When streaming, contains only the suffix not handed off for delta delivery.
    pub stderr: String,
    /// Exact undelivered stdout suffix, appended after streamed raw deltas.
    /// When present use these bytes, not the lossy legacy `stdout` projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<ExactOutputBase64>")]
    #[ts(optional)]
    pub stdout_base64: Option<String>,
    /// Exact undelivered stderr suffix; same contract as `stdoutBase64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<ExactOutputBase64>")]
    #[ts(optional)]
    pub stderr_base64: Option<String>,
    /// Absent only for peers/backends that cannot report capture facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stdout_capture: Option<ProcessOutputCaptureState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stderr_capture: Option<ProcessOutputCaptureState>,
}

/// Supply `deltaBase64` (at most 4 MiB decoded), set `closeStdin` to true,
/// or do both for pipe stdin.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecWriteParams {
    /// Client-supplied, connection-scoped `processId` from the original
    /// `command/exec` request.
    pub process_id: String,
    /// Optional stdin bytes encoded as standard padded base64.
    #[schemars(with = "Option<super::command_exec::StdinDeltaBase64>")]
    #[ts(optional = nullable)]
    pub delta_base64: Option<String>,
    /// Close pipe stdin after queued bytes. PTYs reject requests with this
    /// flag before accepting any bytes from the same request, even when
    /// `deltaBase64` is set. No terminal-control bytes are synthesized.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_stdin: bool,
}

/// Empty success response for `command/exec/write`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecWriteResponse {}

/// Terminate a running `command/exec` session.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecTerminateParams {
    /// Client-supplied, connection-scoped `processId` from the original
    /// `command/exec` request.
    pub process_id: String,
}

/// Empty success response for `command/exec/terminate`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecTerminateResponse {}

/// Resize a running PTY-backed `command/exec` session.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecResizeParams {
    /// Client-supplied, connection-scoped `processId` from the original
    /// `command/exec` request.
    pub process_id: String,
    /// New PTY size in character cells.
    pub size: CommandExecTerminalSize,
}

/// Empty success response for `command/exec/resize`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecResizeResponse {}

/// Stream label for `command/exec/outputDelta` notifications.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CommandExecOutputStream {
    /// stdout stream. PTY mode multiplexes terminal output here.
    Stdout,
    /// stderr stream.
    Stderr,
}
/// Base64-encoded output chunk emitted for a streaming `command/exec` request.
///
/// These notifications are connection-scoped. If the originating connection
/// closes, the server requests termination; this does not confirm process exit.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CommandExecOutputDeltaNotification {
    /// Client-supplied, connection-scoped `processId` from the original
    /// `command/exec` request.
    pub process_id: String,
    /// Output stream for this chunk.
    pub stream: CommandExecOutputStream,
    /// Base64-encoded output bytes.
    #[schemars(with = "ExactOutputBase64")]
    pub delta_base64: String,
    /// True on a final streamed chunk if emitted after output was truncated by `outputBytesCap`. Consult terminal capture for completeness.
    pub cap_reached: bool,
}

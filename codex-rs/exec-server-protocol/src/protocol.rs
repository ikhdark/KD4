use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_file_system::FileSystemSandboxContext;
use codex_file_system::ReadDirectoryPageOptions;
pub use codex_file_system::WalkOptions;
pub use codex_file_system::WalkOutcome;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use codex_shell_command::shell_detect::DetectedShell;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use crate::ProcessId;

pub const INITIALIZE_METHOD: &str = "initialize";
pub const INITIALIZED_METHOD: &str = "initialized";
pub const EXEC_METHOD: &str = "process/start";
/// Incarnation-bound start. Older peers reject this method before launching;
/// never fall back to an unbound start for a public process handle.
pub const EXEC_OWNED_METHOD: &str = "process/startOwned";

/// Additive identity envelope for process operations. Legacy ID-only RPCs
/// retain their original meaning; public process handles always send a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedProcessParams<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    #[serde(flatten)]
    pub params: T,
}
pub const EXEC_READ_METHOD: &str = "process/read";
pub const EXEC_WRITE_METHOD: &str = "process/write";
/// Separate method so older peers reject close rather than silently ignore it.
pub const EXEC_CLOSE_STDIN_METHOD: &str = "process/closeStdin";
pub const EXEC_SIGNAL_METHOD: &str = "process/signal";
pub const EXEC_TERMINATE_METHOD: &str = "process/terminate";
pub const EXEC_OUTPUT_DELTA_METHOD: &str = "process/output";
pub const EXEC_EXITED_METHOD: &str = "process/exited";
pub const EXEC_CLOSED_METHOD: &str = "process/closed";
/// Output capture was lost at `throughSeq`; that sequence carries no bytes.
pub const EXEC_OUTPUT_GAP_METHOD: &str = "process/outputGap";
/// Process observation failed; this is not evidence of an OS exit.
pub const EXEC_FAILED_METHOD: &str = "process/failed";
pub const ENVIRONMENT_INFO_METHOD: &str = "environment/info";
pub const CAPABILITY_MANIFEST_METHOD: &str = "environment/capabilities";
pub const CAPABILITY_QUERY_METHOD: &str = "environment/capabilities/query";
pub const CAPABILITY_MANIFEST_VERSION: u32 = 1;
/// The request was rejected before its operation ran; refresh discovery, not the operation.
pub const STALE_CAPABILITY_MANIFEST_ERROR_CODE: i64 = -32012;
/// Read-only lookup on the selected executor; old peers must refuse, not use host PATH.
pub const LOOKUP_EXECUTABLE_METHOD: &str = "environment/lookupExecutable";
pub const LOOKUP_EXECUTABLES_METHOD: &str = "environment/lookupExecutables";
pub const FS_LOOKUP_BATCH_METHOD: &str = "fs/lookupBatch";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupExecutablesParams {
    pub names: Vec<String>,
    pub cwd: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FsLookupBatchParams {
    pub requests: Vec<codex_file_system::FileSystemLookup>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupExecutableParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_matches: bool,
    pub cwd: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LookupExecutableResponse {
    /// Availability at lookup time only, never trust, launch permission or execution proof.
    pub path: Option<PathUri>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<PathUri>>,
}

pub const FS_READ_FILE_METHOD: &str = "fs/readFile";
/// Stable, size-bounded read that honors the same sandbox context as `fs/readFile`.
/// Older peers return method-not-found.
pub const FS_READ_FILE_BOUNDED_METHOD: &str = "fs/readFileBounded";
pub const FS_OPEN_METHOD: &str = "fs/open";
pub const FS_READ_BLOCK_METHOD: &str = "fs/readBlock";
pub const FS_CLOSE_METHOD: &str = "fs/close";
pub const FS_WRITE_FILE_METHOD: &str = "fs/writeFile";
pub const FS_CREATE_DIRECTORY_METHOD: &str = "fs/createDirectory";
pub const FS_GET_METADATA_METHOD: &str = "fs/getMetadata";
pub const FS_CANONICALIZE_METHOD: &str = "fs/canonicalize";
pub const FS_READ_DIRECTORY_METHOD: &str = "fs/readDirectory";
pub const FS_WALK_METHOD: &str = "fs/walk";
pub const FS_REMOVE_METHOD: &str = "fs/remove";
pub const FS_COPY_METHOD: &str = "fs/copy";
/// Replace or delete a file only if it still holds the expected preimage.
pub const FS_MUTATE_FILE_IF_MATCHES_METHOD: &str = "fs/mutateFileIfMatches";
/// Retained-object extension; older peers reject this method before effects.
pub const FS_MUTATE_FILE_IF_MATCHES_RETAINED_METHOD: &str = "fs/mutateFileIfMatchesRetained";
/// JSON-RPC request method for executor-side HTTP requests.
pub const HTTP_REQUEST_METHOD: &str = "http/request";
/// Idempotently abandon a streaming body; older peers return method-not-found.
pub const HTTP_REQUEST_CANCEL_METHOD: &str = "http/request/cancel";
/// JSON-RPC notification method for streamed executor HTTP response bodies.
pub const HTTP_REQUEST_BODY_DELTA_METHOD: &str = "http/request/bodyDelta";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ByteChunk(#[serde(with = "base64_bytes")] pub Vec<u8>);

impl ByteChunk {
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

impl From<Vec<u8>> for ByteChunk {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub client_name: String,
    #[serde(default)]
    pub resume_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResponse {
    pub session_id: String,
    /// Absent on legacy peers. Support metadata never grants permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability_manifest: Option<CapabilityManifest>,
}

/// A backend-scoped support snapshot, not an authorization or an execution receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityManifest {
    pub schema_version: u32,
    pub backend: String,
    /// Process incarnation, shared across connections to the same backend.
    pub backend_id: String,
    pub backend_version: String,
    /// Opaque fingerprint of the backend's effective runtime configuration.
    pub configuration_revision: String,
    /// Binds the version, backend identity, configuration and supported methods.
    pub revision: String,
    /// Registered request methods only; per-call constraints still apply.
    pub methods: Vec<String>,
    /// False for a partial inventory: omitted operations are unknown, not unsupported.
    #[serde(default = "complete_method_inventory")]
    pub methods_complete: bool,
}

fn complete_method_inventory() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySupport {
    Supported,
    Unsupported,
    Unknown,
}

impl CapabilityManifest {
    /// Method-level support only. Execution must still validate parameters and permissions.
    pub fn method_support(&self, method: &str) -> CapabilitySupport {
        if self.schema_version != CAPABILITY_MANIFEST_VERSION {
            CapabilitySupport::Unknown
        } else if self.methods.iter().any(|registered| registered == method) {
            CapabilitySupport::Supported
        } else if self.methods_complete {
            CapabilitySupport::Unsupported
        } else {
            CapabilitySupport::Unknown
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapabilityQuery {
    /// Empty enumerates known methods. Names are exact, case-sensitive operation IDs.
    #[serde(default)]
    pub methods: Vec<String>,
}

impl CapabilityQuery {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.methods.len() > 64
            || self.methods.iter().any(|method| {
                method.is_empty() || method.len() > 128 || method.chars().any(char::is_control)
            })
        {
            return Err(
                "capability queries accept at most 64 operation IDs, each 1-128 bytes without control characters",
            );
        }
        Ok(())
    }
}

/// Advisory, point-in-time evidence. Missing legacy metadata is explicitly unknown.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityReport {
    pub schema_version: u32,
    pub manifest: Option<CapabilityManifest>,
    pub inventory_complete: bool,
    pub operations: std::collections::BTreeMap<String, CapabilitySupport>,
}

impl CapabilityReport {
    pub fn new(manifest: Option<CapabilityManifest>, query: CapabilityQuery) -> Self {
        let operations = if query.methods.is_empty() {
            manifest
                .as_ref()
                .map(|manifest| {
                    let support = if manifest.schema_version == CAPABILITY_MANIFEST_VERSION {
                        CapabilitySupport::Supported
                    } else {
                        CapabilitySupport::Unknown
                    };
                    manifest
                        .methods
                        .iter()
                        .cloned()
                        .map(|method| (method, support))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            query
                .methods
                .into_iter()
                .map(|method| {
                    let support = manifest
                        .as_ref()
                        .map_or(CapabilitySupport::Unknown, |manifest| {
                            manifest.method_support(&method)
                        });
                    (method, support)
                })
                .collect()
        };
        Self {
            schema_version: CAPABILITY_MANIFEST_VERSION,
            inventory_complete: manifest.as_ref().is_some_and(|manifest| {
                manifest.schema_version == CAPABILITY_MANIFEST_VERSION && manifest.methods_complete
            }),
            manifest,
            operations,
        }
    }
}

/// Information about an execution/filesystem environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentInfo {
    /// Server incarnation, shared by connections and aliases, never approval authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// Operating system of the exec-server host, using Rust target OS names.
    /// Missing values are retained for compatibility with legacy Windows servers.
    #[serde(default)]
    pub operating_system: Option<String>,
    pub shell: ShellInfo,
    /// Working directory inherited by the exec-server process.
    #[serde(default)]
    pub cwd: Option<PathUri>,
}

impl EnvironmentInfo {
    /// Shared process incarnation without probing shell or filesystem availability.
    pub fn local_resource_id() -> String {
        static RESOURCE_ID: std::sync::LazyLock<String> =
            std::sync::LazyLock::new(|| codex_protocol::ThreadId::new().to_string());
        RESOURCE_ID.clone()
    }

    /// Returns information about the current local exec-server process.
    pub fn local() -> std::io::Result<Self> {
        Ok(Self {
            resource_id: Some(Self::local_resource_id()),
            operating_system: Some(std::env::consts::OS.to_string()),
            shell: codex_shell_command::shell_detect::default_user_shell().try_into()?,
            cwd: std::env::current_dir()
                .ok()
                .and_then(|cwd| PathUri::from_host_native_path(cwd).ok()),
        })
    }
}

/// Shell detected for an execution/filesystem environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellInfo {
    /// Stable shell name, for example `zsh`, `bash`, `powershell`, `sh`, or `cmd`.
    pub name: String,
    /// Target-native shell executable path or command name. Fallbacks such as `cmd.exe` need not
    /// be absolute, so this is not a [`PathUri`].
    pub path: String,
}

impl TryFrom<DetectedShell> for ShellInfo {
    type Error = std::io::Error;

    fn try_from(shell: DetectedShell) -> Result<Self, Self::Error> {
        let name = shell.name().to_string();
        let path = shell.shell_path.into_os_string().into_string().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "detected shell executable path cannot be represented as Unicode",
            )
        })?;
        Ok(Self { name, path })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecParams {
    /// Client-chosen logical process handle scoped to this connection/session.
    /// This is a protocol key, not an OS pid.
    pub process_id: ProcessId,
    pub argv: Vec<String>,
    /// Working directory URI, interpreted using the exec-server host's path rules at launch time.
    pub cwd: PathUri,
    #[serde(default)]
    pub env_policy: Option<ExecEnvPolicy>,
    pub env: HashMap<String, String>,
    pub tty: bool,
    /// Keep non-tty stdin writable through `process/write`.
    #[serde(default)]
    pub pipe_stdin: bool,
    /// Optional process-visible argv0 override for command aliases rather than paths.
    pub arg0: Option<String>,
    /// Legacy compatibility metadata; KD4 launches the supplied argv without a sandbox wrapper.
    #[serde(default)]
    pub sandbox: Option<FileSystemSandboxContext>,
    /// Must be false: KD4 rejects requests that require managed-network enforcement.
    #[serde(default)]
    pub enforce_managed_network: bool,
    /// Legacy input recognized only to reject unsupported managed proxy requests.
    #[serde(default)]
    pub managed_network: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecEnvPolicy {
    pub inherit: ShellEnvironmentPolicyInherit,
    pub ignore_default_excludes: bool,
    pub exclude: Vec<String>,
    pub r#set: HashMap<String, String>,
    pub include_only: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResponse {
    pub process_id: ProcessId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadParams {
    pub process_id: ProcessId,
    /// Last observed sequence, exclusive; omitted or zero starts from the beginning.
    /// A cursor beyond the process's last available sequence is invalid.
    pub after_seq: Option<u64>,
    /// Soft output budget: the first available chunk is returned whole even if larger.
    pub max_bytes: Option<usize>,
    /// Maximum wait in milliseconds; omitted or zero returns immediately.
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessOutputChunk {
    pub seq: u64,
    pub stream: ExecOutputStream,
    pub chunk: ByteChunk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResponse {
    pub chunks: Vec<ProcessOutputChunk>,
    pub next_seq: u64,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub closed: bool,
    pub failure: Option<String>,
    /// Output before `through_seq` is unavailable, not a process failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_gap: Option<ProcessOutputGap>,
    /// Whether the executor classified the process failure as a sandbox denial.
    /// A false value while output is still open is provisional. A failed read
    /// does not establish a complete negative assessment of discarded output.
    #[serde(default)]
    pub sandbox_denied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessOutputGap {
    pub through_seq: u64,
    /// Authoritative exit position, including when output around it was evicted.
    pub exit_seq: Option<u64>,
    /// The eviction watermark when the legacy throughSeq also covers producer
    /// capture losses. Zero means no eviction occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evicted_through_seq: Option<u64>,
    /// Producer capture losses are single positions, not discarded prefixes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capture_incomplete: Vec<ProcessCaptureGap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessCaptureGap {
    pub seq: u64,
    pub stream: ExecOutputStream,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteParams {
    pub process_id: ProcessId,
    pub chunk: ByteChunk,
    /// Retry identity. Canonical decimal IDs and `local-<decimal>` IDs are
    /// sequenced per process; expired sequences are rejected, never rewritten.
    /// Other opaque IDs retain only bounded recent-write deduplication.
    pub write_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteStatus {
    Accepted,
    UnknownProcess,
    StdinClosed,
    Starting,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResponse {
    pub status: WriteStatus,
}

/// Idempotently close pipe input after accepted writes; never synthesize terminal EOF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CloseStdinParams {
    pub process_id: ProcessId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSignal {
    Interrupt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalParams {
    pub process_id: ProcessId,
    pub signal: ProcessSignal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignalResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminateParams {
    pub process_id: ProcessId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminateResponse {
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileResponse {
    pub data_base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileBoundedParams {
    pub path: PathUri,
    /// Largest file size the caller accepts. Larger files yield `dataBase64: null`.
    pub max_bytes: usize,
    /// When set, every open must stay beneath this root after resolving links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confined_root: Option<PathUri>,
    #[serde(default)]
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileBoundedResponse {
    /// `null` when the file exceeds `maxBytes` or changed while it was read.
    pub data_base64: Option<String>,
}

pub const FS_READ_FILE_RANGE_METHOD: &str = "fs/readFileRange";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FsReadFileRangeParams {
    pub path: PathUri,
    pub start: u64,
    pub len: usize,
    /// Compare the previous page's weak metadata token; not a snapshot binding.
    pub expected_revision: Option<String>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadFileRangeResponse {
    pub data_base64: String,
    pub file_bytes: u64,
    /// Weak metadata revision. Equal tokens do not prove equal content versions.
    pub revision: String,
}

/// Hashes one opened regular file on the executor. Older peers return
/// method-not-found; never fall back to per-page or host-side reads.
pub const FS_CHECKSUM_FILE_METHOD: &str = "fs/checksumFile";
/// Idempotently abandon a checksum by `cancelId`, bypassing request ordering.
/// Unknown or finished ids are no-ops; older peers return method-not-found.
pub const FS_CHECKSUM_FILE_CANCEL_METHOD: &str = "fs/checksumFileCancel";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FsChecksumFileParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
    /// Opt-in, constant-space encoding and newline diagnostics in the same pass.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_text_diagnostics: bool,
    /// Client-chosen id for `fs/checksumFileCancel`; one still active on this
    /// connection is refused. Absent: the pass cannot be cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsChecksumFileCancelParams {
    pub cancel_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsChecksumFileResponse {
    /// `None` when a source change or replacement was detected. A digest
    /// identifies the observed byte stream, not a snapshot under concurrent writes.
    pub digest: Option<codex_file_system::FileDigest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsOpenParams {
    pub handle_id: String,
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsOpenResponse {
    pub handle_id: String,
    /// Missing on older peers; they support one standard block per call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_read_block_len: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadBlockParams {
    pub handle_id: String,
    pub offset: u64,
    pub len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadBlockResponse {
    pub chunk: ByteChunk,
    pub eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCloseParams {
    pub handle_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCloseResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteFileParams {
    pub path: PathUri,
    pub data_base64: String,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWriteFileResponse {}

/// Absent `expected_base64` expects no file; absent `replacement_base64` deletes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FsMutateFileIfMatchesParams {
    pub path: PathUri,
    pub expected_base64: Option<String>,
    pub replacement_base64: Option<String>,
    #[serde(default)]
    pub retention: codex_file_system::FileMutationRetention,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsMutateFileIfMatchesResponse {
    pub outcome: FsFileMutationOutcome,
}

/// Wire form of [`codex_file_system::FileMutationOutcome`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FsFileMutationOutcome {
    Committed,
    CommittedRetained { file: codex_file_system::RetainedFile },
    Unchanged,
    Conflict,
    #[serde(rename_all = "camelCase")]
    RecoveryRequired {
        retained_path: std::path::PathBuf,
        message: String,
        // Keep the legacy variant tag so older peers conservatively report
        // recovery (and never blindly retry) after a committed write.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        committed: bool,
    },
}

impl From<codex_file_system::FileMutationOutcome> for FsFileMutationOutcome {
    fn from(outcome: codex_file_system::FileMutationOutcome) -> Self {
        match outcome {
            codex_file_system::FileMutationOutcome::Committed => Self::Committed,
            codex_file_system::FileMutationOutcome::CommittedRetained { file } => Self::CommittedRetained { file },
            codex_file_system::FileMutationOutcome::Unchanged => Self::Unchanged,
            codex_file_system::FileMutationOutcome::Conflict => Self::Conflict,
            codex_file_system::FileMutationOutcome::RecoveryRequired {
                retained_path,
                message,
            } => Self::RecoveryRequired {
                retained_path,
                message,
                committed: false,
            },
            codex_file_system::FileMutationOutcome::CommittedCleanupRequired {
                retained_path,
                message,
            } => Self::RecoveryRequired {
                retained_path,
                message,
                committed: true,
            },
        }
    }
}

impl From<FsFileMutationOutcome> for codex_file_system::FileMutationOutcome {
    fn from(outcome: FsFileMutationOutcome) -> Self {
        match outcome {
            FsFileMutationOutcome::Committed => Self::Committed,
            FsFileMutationOutcome::CommittedRetained { file } => Self::CommittedRetained { file },
            FsFileMutationOutcome::Unchanged => Self::Unchanged,
            FsFileMutationOutcome::Conflict => Self::Conflict,
            FsFileMutationOutcome::RecoveryRequired {
                retained_path,
                message,
                committed: true,
            } => Self::CommittedCleanupRequired {
                retained_path,
                message,
            },
            FsFileMutationOutcome::RecoveryRequired {
                retained_path,
                message,
                committed: false,
            } => Self::RecoveryRequired {
                retained_path,
                message,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCreateDirectoryParams {
    pub path: PathUri,
    pub recursive: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCreateDirectoryResponse {}

/// Separate from ordinary recursive creation so old peers refuse before creating anything.
pub const FS_CREATE_PATCH_PARENTS_METHOD: &str = "fs/createPatchParents";
pub const FS_SETTLE_PATCH_PARENTS_METHOD: &str = "fs/settlePatchParents";
pub const PATCH_PARENTS_LEASE_ID_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCreatePatchParentsParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status", content = "leaseId")]
pub enum FsCreatePatchParentsResponse {
    NoLease,
    Leased(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsSettlePatchParentsParams {
    pub lease_id: String,
    pub rollback: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "status", content = "error")]
pub enum FsSettlePatchParentsResponse {
    Settled,
    /// The lease was consumed even though the filesystem could not finish settlement.
    SettlementFailed(crate::JSONRPCErrorError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
    /// Opt in to a directory policy query; ordinary metadata pays no extra I/O.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_directory_case_sensitivity: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsGetMetadataResponse {
    pub is_directory: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    /// Absent for legacy peers, unsupported filesystems, or ordinary requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory_case_sensitive: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCanonicalizeParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCanonicalizeResponse {
    pub path: PathUri,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryParams {
    pub path: PathUri,
    pub sandbox: Option<FileSystemSandboxContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pagination: Option<ReadDirectoryPageOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryEntry {
    pub file_name: String,
    pub is_directory: bool,
    pub is_file: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryResponse {
    pub entries: Vec<FsReadDirectoryEntry>,
    /// Acknowledges pagination; older executors may ignore the request field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pagination: Option<FsReadDirectoryPageInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsReadDirectoryPageInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsWalkParams {
    pub path: PathUri,
    pub options: WalkOptions,
    pub sandbox: Option<FileSystemSandboxContext>,
}

pub type FsWalkResponse = WalkOutcome;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsRemoveParams {
    pub path: PathUri,
    pub recursive: Option<bool>,
    pub force: Option<bool>,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsRemoveResponse {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCopyParams {
    pub source_path: PathUri,
    pub destination_path: PathUri,
    pub recursive: bool,
    pub sandbox: Option<FileSystemSandboxContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsCopyResponse {}

/// HTTP header represented in the executor protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpHeader {
    /// Header name as it appears on the HTTP wire.
    pub name: String,
    /// ASCII text or a lossless representation of opaque HTTP field bytes.
    pub value: HttpHeaderValue,
}

impl HttpHeader {
    /// Copies a wire value without changing its bytes. HTTP parsers must still
    /// validate the value before using it in a request or response.
    pub fn from_bytes(name: &str, value: &[u8]) -> Self {
        let value = match std::str::from_utf8(value) {
            Ok(text) if text.is_ascii() => HttpHeaderValue::Text(text.to_owned()),
            _ => HttpHeaderValue::Opaque {
                base64: value.to_vec().into(),
            },
        };
        Self {
            name: name.to_owned(),
            value,
        }
    }
}

/// Legacy ASCII values serialize as strings; opaque bytes as `{"base64": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HttpHeaderValue {
    Text(String),
    Opaque { base64: ByteChunk },
}

impl HttpHeaderValue {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Opaque { base64 } => &base64.0,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Opaque { .. } => None,
        }
    }
}

/// Redirect behavior for an executor-side HTTP request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HttpRedirectPolicy {
    /// Follow redirects using the HTTP client's normal limits.
    #[default]
    Follow,
    /// Return the redirect response without following its location.
    Stop,
}

/// Executor-side HTTP request envelope.
///
/// This intentionally stays transport-shaped rather than MCP-shaped so callers
/// can use it for Streamable HTTP, OAuth discovery, and future executor-owned
/// HTTP probes without introducing one protocol method per higher-level use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestParams {
    /// HTTP method, for example `GET`, `POST`, or `DELETE`.
    pub method: String,
    /// Absolute `http://` or `https://` URL.
    pub url: String,
    /// Ordered request headers. Repeated header names are preserved.
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
    /// Optional request body bytes.
    #[serde(default, rename = "bodyBase64")]
    pub body: Option<ByteChunk>,
    /// Request timeout in milliseconds.
    ///
    /// Omitted or `null` disables the timeout. A number applies that exact
    /// millisecond deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Whether the executor should follow HTTP redirects.
    #[serde(default)]
    pub redirect_policy: HttpRedirectPolicy,
    /// Caller-chosen stream id for `http/request/bodyDelta` notifications.
    ///
    /// For streamed requests, the id must remain unique on a connection until
    /// the terminal body delta arrives, even if the caller stops reading early.
    /// Failure before streaming starts releases the id with the RPC error;
    /// connection teardown ends all reservations without requiring a final delta.
    /// Buffered requests also carry this field for a consistent envelope, but do
    /// not reserve a stream id or emit body deltas: their RPC response or error
    /// completes the request.
    pub request_id: String,
    /// Return after response headers and stream the response body as deltas.
    #[serde(default)]
    pub stream_response: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestCancelParams {
    pub request_id: String,
}

/// HTTP response envelope returned from an executor `http/request` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestResponse {
    /// Numeric HTTP response status code.
    pub status: u16,
    /// Ordered response headers. Repeated header names are preserved.
    pub headers: Vec<HttpHeader>,
    /// Buffered response body bytes. Empty when `streamResponse` is true.
    #[serde(rename = "bodyBase64")]
    pub body: ByteChunk,
}

/// Ordered response-body frame for `streamResponse` HTTP requests.
///
/// Headers are returned in the `http/request` response so the caller can choose
/// a parser immediately; body bytes then arrive on this notification stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRequestBodyDeltaNotification {
    /// Request id from the streamed `http/request` call.
    pub request_id: String,
    /// Monotonic one-based body frame sequence number.
    pub seq: u64,
    /// Response-body bytes carried by this frame.
    #[serde(rename = "deltaBase64")]
    pub delta: ByteChunk,
    /// Marks response-body EOF. No later deltas are expected for this request.
    #[serde(default)]
    pub done: bool,
    /// Terminal stream error. Set only on the final notification.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
    Pty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutputDeltaNotification {
    pub process_id: ProcessId,
    pub seq: u64,
    pub stream: ExecOutputStream,
    pub chunk: ByteChunk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecExitedNotification {
    pub process_id: ProcessId,
    pub seq: u64,
    pub exit_code: i32,
    #[serde(default)]
    pub sandbox_denied: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecClosedNotification {
    pub process_id: ProcessId,
    pub seq: u64,
    /// Final output assessment; absent when diagnostics were incomplete or the peer is legacy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_denied: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecOutputGapNotification {
    pub process_id: ProcessId,
    pub through_seq: u64,
    /// The stream whose producer stopped without an EOF receipt, when this gap
    /// is that capture loss rather than eviction; absent from legacy peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_incomplete: Option<ExecOutputStream>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecFailedNotification {
    pub process_id: ProcessId,
    pub message: String,
}

mod base64_bytes {
    use super::BASE64_STANDARD;
    use base64::Engine as _;
    use base64::display::Base64Display;
    use serde::Deserializer;
    use serde::Serializer;
    use serde::de::Visitor;

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(&Base64Display::new(bytes, &BASE64_STANDARD))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ByteChunkVisitor;

        impl Visitor<'_> for ByteChunkVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a standard base64 string")
            }

            fn visit_str<E: serde::de::Error>(self, encoded: &str) -> Result<Self::Value, E> {
                BASE64_STANDARD.decode(encoded).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(ByteChunkVisitor)
    }
}


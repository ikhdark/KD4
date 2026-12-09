use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_file_system::FileSystemSandboxContext;

use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use crate::ProcessId;


/// Operation names used by the native advisory capability manifest.
pub const EXEC_METHOD: &str = "process/start";
pub const EXEC_OWNED_METHOD: &str = "process/startOwned";
pub const EXEC_READ_METHOD: &str = "process/read";
pub const EXEC_WRITE_METHOD: &str = "process/write";
pub const EXEC_CLOSE_STDIN_METHOD: &str = "process/closeStdin";
pub const EXEC_SIGNAL_METHOD: &str = "process/signal";
pub const EXEC_TERMINATE_METHOD: &str = "process/terminate";
pub const CAPABILITY_MANIFEST_METHOD: &str = "environment/capabilities";
pub const CAPABILITY_MANIFEST_VERSION: u32 = 1;
pub const LOOKUP_EXECUTABLE_METHOD: &str = "environment/lookupExecutable";
pub const LOOKUP_EXECUTABLES_METHOD: &str = "environment/lookupExecutables";
pub const FS_LOOKUP_BATCH_METHOD: &str = "fs/lookupBatch";
pub const FS_READ_FILE_METHOD: &str = "fs/readFile";
pub const FS_READ_FILE_BOUNDED_METHOD: &str = "fs/readFileBounded";
pub const FS_WRITE_FILE_METHOD: &str = "fs/writeFile";
pub const FS_CREATE_DIRECTORY_METHOD: &str = "fs/createDirectory";
pub const FS_GET_METADATA_METHOD: &str = "fs/getMetadata";
pub const FS_CANONICALIZE_METHOD: &str = "fs/canonicalize";
pub const FS_READ_DIRECTORY_METHOD: &str = "fs/readDirectory";
pub const FS_WALK_METHOD: &str = "fs/walk";
pub const FS_REMOVE_METHOD: &str = "fs/remove";
pub const FS_COPY_METHOD: &str = "fs/copy";
pub const FS_MUTATE_FILE_IF_MATCHES_METHOD: &str = "fs/mutateFileIfMatches";
pub const FS_READ_FILE_RANGE_METHOD: &str = "fs/readFileRange";
pub const FS_CHECKSUM_FILE_METHOD: &str = "fs/checksumFile";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookupExecutablesParams {
    pub names: Vec<String>,
    pub cwd: PathUri,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecParams {
    /// Caller-chosen logical handle scoped to the local process owner, not an OS pid.
    pub process_id: ProcessId,
    pub argv: Vec<String>,
    /// Working directory URI, resolved on the local filesystem at launch time.
    pub cwd: PathUri,
    pub env: HashMap<String, String>,
    pub tty: bool,
    /// Keep non-tty stdin writable after launch.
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
    /// The eviction watermark when `through_seq` also covers producer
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


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProcessSignal {
    Interrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExecOutputStream {
    Stdout,
    Stderr,
    Pty,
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

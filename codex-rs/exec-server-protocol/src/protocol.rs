use std::collections::HashMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_file_system::FileSystemSandboxContext;

use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde::Serialize;

use crate::ProcessId;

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

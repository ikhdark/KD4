//! Bind a worker's native byte measurements to the operation that produced them.

use std::sync::Arc;

use codex_agent_task_store::AttemptId;
use codex_protocol::items::LOCAL_ENVIRONMENT_ID;
use codex_tool_artifacts::source::ranges::LiveLineRead;
use codex_utils_path_uri::PathUri;
use codex_utils_string::is_sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::OperationAttempt;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct WorkerObservation {
    attempt_id: AttemptId,
    pub(crate) read: Option<WorkerRead>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_lines: Option<LiveLineRead>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct WorkerRead {
    pub(crate) source: ReadSource,
    pub(crate) sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_sha256: Option<String>,
    pub(crate) bytes: u64,
    pub(crate) ranges: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadSource {
    File {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<String>,
    },
    Recovery {
        origin_call_id: String,
        artifact: String,
    },
}

impl WorkerRead {
    fn from_signal(signal: &Value) -> Option<Self> {
        let receipt = signal.get("native_read")?;
        let sha256 = receipt["contentSha256"].as_str().filter(|hash| is_sha256_hex(hash))?;
        let bytes = receipt["contentBytes"].as_u64()?;
        let mut ranges = Vec::<(u64, u64)>::deserialize(&receipt["ranges"]).ok()?;
        ranges.retain(|&(start, end)| end <= bytes && (start < end || (bytes == 0 && start == 0)));
        let source = if let Some(origin) = receipt["originCallId"].as_str() {
            // Only authenticated same-thread snapshot recovery supplies this pair.
            ReadSource::Recovery {
                origin_call_id: origin.to_owned(),
                artifact: receipt["recoveredArtifactId"].as_str()?.to_owned(),
            }
        } else {
            let scope = &signal["semantic_evidence"]["scope"];
            if scope["environment"] != LOCAL_ENVIRONMENT_ID {
                return None;
            }
            // PathUri rejects host contexts and historical Git query parameters.
            let uri = PathUri::parse(scope["canonical_uri"].as_str()?).ok()?;
            ReadSource::File {
                uri: uri.to_string(),
                snapshot: receipt["snapshotArtifactId"].as_str().map(str::to_owned),
            }
        };
        // A negative search can bind a retained snapshot but contributes no bytes.
        if ranges.is_empty() && !matches!(source, ReadSource::File { snapshot: Some(_), .. }) {
            return None;
        }
        let source_sha256 = receipt["sourceSha256"].as_str().filter(|hash| is_sha256_hex(hash)).map(str::to_ascii_lowercase);
        Some(Self { source, sha256: sha256.to_ascii_lowercase(), source_sha256, bytes, ranges })
    }
}

impl OperationAttempt {
    /// A successful inspection or command can support a directory investigation.
    /// Only literal file and recovery signals can establish source coverage.
    pub fn record_worker_observation(&mut self, attempt_id: AttemptId, signal: Option<&Value>) {
        let read = signal.and_then(WorkerRead::from_signal);
        let live_lines = signal.and_then(|s| s.get("live_line_read"))
            .and_then(|value| LiveLineRead::deserialize(value).ok());
        if signal.is_none() || read.is_some() || live_lines.is_some() {
            self.worker_observation = Some(Arc::new(WorkerObservation { attempt_id, read, live_lines }));
        }
    }

    pub(crate) fn worker_observation(&self, thread: &str, attempt: AttemptId) -> Option<&WorkerObservation> {
        self.worker_observation.as_deref()
            .filter(|read| self.thread_id == thread && read.attempt_id == attempt)
    }
}

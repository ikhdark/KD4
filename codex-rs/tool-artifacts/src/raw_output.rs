//! Raw capture state, evidence references and model projections.
use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use crate::{
    COMMAND_LOG_CEILING_RECOVERY_HINT, MAX_COMMAND_LOG_BYTES, MAX_RAW_OUTPUT_ARTIFACT_BYTES,
    RetentionLimitReason, RetrievalAvailability, ToolOutputArtifactId,
};

/// Producer bytes a plain command log did not append after reaching
/// [`MAX_COMMAND_LOG_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandLogCeilingGap {
    pub omitted_bytes: u64,
    /// The log is also incomplete for another reason (output gap, write failure,
    /// capture dropped before finalization), so total loss is unknown.
    pub other_loss: bool,
}

impl CommandLogCeilingGap {
    pub fn metadata(&self) -> Value {
        serde_json::json!({
            "limit_bytes": MAX_COMMAND_LOG_BYTES,
            "omitted_bytes": self.omitted_bytes,
            "other_loss": self.other_loss,
            "recovery_hint": COMMAND_LOG_CEILING_RECOVERY_HINT,
        })
    }
}

#[derive(Debug, Clone)]
pub enum RawOutputArtifact {
    /// EOF was observed without loss and there are no bytes to retain.
    Empty,
    Pending {
        codex_home: PathBuf,
        thread_id: String,
    },
    Stored {
        id: ToolOutputArtifactId,
        path: PathBuf,
        bytes: u64,
        truncated: bool,
        handle: Arc<File>,
        finalized: bool,
        /// Set only for a plain command log that reached its ceiling.
        ceiling_gap: Option<CommandLogCeilingGap>,
    },
    Failed {
        id: Option<ToolOutputArtifactId>,
        message: String,
        owned_path: Option<PathBuf>,
        bytes: u64,
    },
}

impl PartialEq for RawOutputArtifact {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (
                Self::Pending {
                    codex_home: left_home,
                    thread_id: left_thread,
                },
                Self::Pending {
                    codex_home: right_home,
                    thread_id: right_thread,
                },
            ) => left_home == right_home && left_thread == right_thread,
            (
                Self::Stored {
                    id: left_id,
                    path: left_path,
                    bytes: left_bytes,
                    truncated: left_truncated,
                    ..
                },
                Self::Stored {
                    id: right_id,
                    path: right_path,
                    bytes: right_bytes,
                    truncated: right_truncated,
                    ..
                },
            ) => {
                left_id == right_id
                    && left_path == right_path
                    && left_bytes == right_bytes
                    && left_truncated == right_truncated
            }
            (
                Self::Failed {
                    id: left_id,
                    message: left_message,
                    owned_path: left_path,
                    bytes: left_bytes,
                },
                Self::Failed {
                    id: right_id,
                    message: right_message,
                    owned_path: right_path,
                    bytes: right_bytes,
                },
            ) => {
                left_id == right_id
                    && left_message == right_message
                    && left_path == right_path
                    && left_bytes == right_bytes
            }
            _ => false,
        }
    }
}

impl Eq for RawOutputArtifact {}

impl RawOutputArtifact {
    /// Point-in-time recovery facts, not a retention lease or proof of delivery.
    /// Unknown producer loss must not be reported as zero missing bytes.
    pub fn output_reference(artifact: Option<&Self>) -> Value {
        let ceiling = match artifact {
            Some(Self::Stored { ceiling_gap: Some(gap), finalized, .. }) => Some((*gap, *finalized)),
            _ => None,
        };
        let (owner, id, bytes, complete, availability) = match artifact {
            Some(Self::Empty) => (None, None, Some(0), true, RetrievalAvailability::Unavailable),
            Some(Self::Pending { thread_id, .. }) =>
                (Some(thread_id.as_str()), None, None, false, RetrievalAvailability::Pending),
            Some(stored @ Self::Stored { id, path, bytes, finalized, .. }) => (
                path.parent().and_then(Path::file_name).and_then(|name| name.to_str()),
                Some(*id), Some(*bytes), stored.capture_finalized_complete(),
                if *finalized { RetrievalAvailability::Available } else { RetrievalAvailability::Pending },
            ),
            Some(Self::Failed { id, owned_path, bytes, .. }) => (
                owned_path.as_deref().and_then(Path::parent)
                    .and_then(Path::file_name).and_then(|name| name.to_str()),
                *id, Some(*bytes), false,
                if id.is_some() { RetrievalAvailability::Unknown } else { RetrievalAvailability::Unavailable },
            ),
            None => (None, None, None, false, RetrievalAvailability::Unavailable),
        };
        let mut reference = serde_json::json!({
            "owner_thread_id": owner,
            "artifact_id": id.map(|id| id.to_string()),
            "capture_complete": complete,
            "retained_bytes": bytes,
            // A finalized ceiling gap is exact unless another loss also occurred.
            "missing_bytes": if complete { Some(0u64) } else {
                ceiling.filter(|(gap, finalized)| *finalized && !gap.other_loss)
                    .map(|(gap, _)| gap.omitted_bytes)
            },
            "retrieval_availability": availability,
        });
        if !complete {
            reference["missing_bytes_reason"] = match ceiling {
                Some((gap, finalized)) => format!(
                    "Capture stopped at the {MAX_COMMAND_LOG_BYTES}-byte per-command log ceiling; {} producer bytes after it were not captured{}{}. {COMMAND_LOG_CEILING_RECOVERY_HINT}",
                    gap.omitted_bytes,
                    if finalized { "" } else { " so far" },
                    if gap.other_loss { "; other producer loss is not quantified" } else { "" },
                ).into(),
                None => "Producer loss is not quantified; pending capture or retained bytes alone do not establish total output.".into(),
            };
        }
        if let Some(id) = id {
            reference["recovery"] = serde_json::json!({
                "tool":"read_tool_output", "arguments":{
                    "artifact_id":id.to_string(),
                    "selectors":[{"kind":"tail","lines":200,"max_bytes":4096}]
                }
            });
        }
        reference
    }

    pub fn is_plain_command_log(&self) -> bool {
        matches!(self, Self::Stored { path, .. } | Self::Failed { owned_path: Some(path), .. }
            if path.parent().and_then(|p| p.parent()).and_then(|p| p.file_name())
                == Some(std::ffi::OsStr::new("command-output")))
    }

    pub fn capture_finalized_complete(&self) -> bool {
        matches!(
            self,
            Self::Stored {
                finalized: true,
                truncated: false,
                ..
            }
        )
    }


    pub fn pending(codex_home: &Path, thread_id: &str) -> Self {
        Self::Pending {
            codex_home: codex_home.to_path_buf(),
            thread_id: thread_id.to_string(),
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Failed {
            id: None,
            message: message.into(),
            owned_path: None,
            bytes: 0,
        }
    }

    pub fn render_for_model(&self) -> String {
        match self {
            Self::Empty | Self::Pending { .. } => String::new(),
            Self::Stored {
                id,
                bytes,
                truncated,
                ..
            } => {
                let suffix = if *truncated {
                    ", incomplete capture"
                } else {
                    ""
                };
                format!("Raw output artifact: {id} ({bytes} bytes retained{suffix})")
            }
            Self::Failed {
                id: Some(id),
                bytes,
                ..
            } => format!("Raw output artifact {id} unavailable ({bytes} bytes retained)"),
            Self::Failed { .. } => "Raw output artifact unavailable".to_string(),
        }
    }

    pub fn model_projection(
        &self,
    ) -> (Option<ToolOutputArtifactId>, Option<u64>, Option<String>) {
        match self {
            Self::Empty => (None, Some(0), None),
            Self::Pending { .. } => (None, None, None),
            Self::Stored { id, bytes, .. } => (Some(*id), Some(*bytes), None),
            Self::Failed { id, bytes, .. } if self.is_plain_command_log() => (
                *id, Some(*bytes), Some("command log capture is incomplete".to_string()),
            ),
            Self::Failed { .. } => (
                None,
                None,
                Some("raw output artifact storage failed".to_string()),
            ),
        }
    }

    /// Format a recovery notice only for coordinates supplied by the output
    /// producer for the retained source, not inferred from the rendered text.
    pub fn reduction_notice(
        &self,
        source: &str,
        first_omitted_lines: Option<(usize, usize)>,
    ) -> Option<String> {
        let Self::Stored { id, bytes, .. } = self else {
            return None;
        };
        if *bytes != source.len() as u64 {
            return None;
        }
        let (start, end) = first_omitted_lines?;
        // The first recovery request stays bounded even for a large contiguous omission.
        let end = end.min(start.saturating_add(199));
        if start == 0 || start > end || source.lines().nth(end - 1).is_none() {
            return None;
        }
        Some(format!(
            "[command output reduced; recover the first omitted lines with read_tool_output: {{\"artifact_id\":\"{id}\",\"selectors\":[{{\"kind\":\"lines\",\"start\":{start},\"end\":{end}}}]}}. Selection completeness does not mean full artifact delivery; do not rerun the producer.]"
        ))
    }

    pub fn retained_bytes(&self) -> Option<u64> {
        match self {
            Self::Empty => Some(0),
            Self::Pending { .. } => None,
            Self::Stored { bytes, .. } => Some(*bytes),
            Self::Failed { .. } => None,
        }
    }

    /// Exclusive end that recovery selectors over this capture's stream offsets
    /// may name. A live writer has not received the producer's coalesced bytes
    /// yet, and readers wait for finish, which appends them; only finalized
    /// lengths are final. Live retention never exceeds the raw cap.
    pub fn recovery_selector_bound(&self) -> Option<u64> {
        match self {
            Self::Stored {
                bytes,
                finalized: true,
                ..
            } => Some(*bytes),
            Self::Stored { bytes, .. } => Some((*bytes).max(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64)),
            Self::Empty | Self::Pending { .. } | Self::Failed { .. } => None,
        }
    }

    pub fn retention_limit_hit(&self) -> bool {
        self.retention_limit().is_some()
    }

    pub fn retention_limit_reason(&self) -> Option<&'static str> {
        self.retention_limit().map(RetentionLimitReason::as_str)
    }

    pub fn retention_limit(&self) -> Option<RetentionLimitReason> {
        match self {
            Self::Stored { ceiling_gap: Some(_), .. } => Some(RetentionLimitReason::PerCommandLogCeiling),
            Self::Stored { truncated: true, .. } if !self.is_plain_command_log() => {
                Some(RetentionLimitReason::PerArtifactSafetyLimit)
            }
            Self::Empty | Self::Pending { .. } | Self::Stored { .. } | Self::Failed { .. } => None,
        }
    }
}

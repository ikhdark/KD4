//! Encodes captured items into JSONL, choosing inline or artifact storage.

mod stdout_alias;

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use codex_protocol::protocol::CURRENT_ROLLOUT_FORMAT_VERSION;
use codex_protocol::protocol::DiagnosticOrigin;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

use super::CapturedRolloutItem;
use super::CapturedRolloutPayload;
use super::JsonlWriter;
use stdout_alias::AliasedCommandCompletion;
use stdout_alias::AliasedCommandLine;
use stdout_alias::CommandWithStdoutAlias;
use stdout_alias::stdout_alias_saves_bytes;

/// The `timestamp` of every rollout record.
pub(super) const RECORD_TIMESTAMP_FORMAT: &[FormatItem] =
    format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z");

#[derive(serde::Serialize)]
pub(super) struct RolloutLineRef<'a> {
    pub(super) timestamp: String,
    pub(super) format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) diagnostic_origin: Option<&'a DiagnosticOrigin>,
    #[serde(flatten)]
    pub(super) item: &'a RolloutItem,
}

impl<'a> RolloutLineRef<'a> {
    pub(super) fn new(item: &'a RolloutItem, captured_at: OffsetDateTime) -> std::io::Result<Self> {
        let timestamp = captured_at
            .format(RECORD_TIMESTAMP_FORMAT)
            .map_err(timestamp_not_formatted)?;
        Ok(Self {
            timestamp,
            format_version: CURRENT_ROLLOUT_FORMAT_VERSION,
            diagnostic_origin: None,
            item,
        })
    }

    // Project only onto the persisted payload. Provider input, live events and
    // canonical history hashes must not acquire local diagnostic fields.
    fn projected(&self) -> impl serde::Serialize + '_ {
        use codex_protocol::models::ResponseItem;
        use codex_protocol::protocol::EventMsg;

        #[derive(serde::Serialize)]
        #[serde(untagged)]
        enum Payload<'a> {
            Call {
                #[serde(flatten)]
                call: &'a ResponseItem,
                #[serde(skip_serializing_if = "Option::is_none")]
                turn_id: Option<&'a str>,
                // Explicit null forbids inferring a request from record order.
                sampling_request_id: Option<&'a str>,
            },
            Event {
                #[serde(flatten)]
                event: &'a EventMsg,
                turn_id: &'a str,
            },
        }

        #[derive(serde::Serialize)]
        #[serde(untagged)]
        enum Line<'a> {
            Ordinary(&'a RolloutLineRef<'a>),
            Observed {
                timestamp: &'a str,
                format_version: u32,
                #[serde(skip_serializing_if = "Option::is_none")]
                diagnostic_origin: Option<&'a DiagnosticOrigin>,
                #[serde(rename = "type")]
                kind: &'static str,
                payload: Payload<'a>,
            },
        }

        let turn_id = self.diagnostic_origin.and_then(|origin| origin.turn_id.as_deref());
        let (kind, payload) = match self.item {
            RolloutItem::ResponseItem(call) if self.item.is_origin_diagnostic()
                && self.diagnostic_origin.is_some() => {
                ("response_item", Payload::Call {
                    call,
                    turn_id: call.turn_id().or(turn_id),
                    sampling_request_id: self.diagnostic_origin
                        .and_then(|origin| origin.sampling_request_id.as_deref()),
                })
            }
            RolloutItem::EventMsg(event @ (EventMsg::Warning(_) | EventMsg::Error(_)
                | EventMsg::StreamError(_) | EventMsg::ModelReroute(_))) => {
                let Some(turn_id) = turn_id else { return Line::Ordinary(self) };
                ("event_msg", Payload::Event { event, turn_id })
            }
            _ => return Line::Ordinary(self),
        };
        Line::Observed {
            timestamp: &self.timestamp,
            format_version: self.format_version,
            diagnostic_origin: self.diagnostic_origin,
            kind,
            payload,
        }
    }

    pub(super) fn write_jsonl(&self, mut writer: impl Write) -> std::io::Result<()> {
        use codex_protocol::items::TurnItem;
        use codex_protocol::protocol::EventMsg;
        use codex_protocol::protocol::ItemCompletedEvent;

        if let RolloutItem::EventMsg(EventMsg::ItemCompleted(ItemCompletedEvent {
            thread_id,
            turn_id,
            item: TurnItem::CommandExecution(command),
            completed_at_ms,
        })) = self.item {
            let alias = command.stdout.as_deref().is_some_and(|stdout| {
                Some(stdout) == command.aggregated_output.as_deref()
                    && stdout_alias_saves_bytes(stdout)
            });
            if !alias {
                serde_json::to_writer(&mut writer, self)?;
                return writer.write_all(b"\n");
            }
            let line = AliasedCommandLine {
                timestamp: &self.timestamp,
                format_version: self.format_version,
                diagnostic_origin: self.diagnostic_origin,
                kind: "event_msg",
                payload: AliasedCommandCompletion {
                    kind: "item_completed",
                    thread_id,
                    turn_id,
                    item: CommandWithStdoutAlias { command },
                    completed_at_ms: *completed_at_ms,
                },
            };
            serde_json::to_writer(&mut writer, &line)?;
        } else {
            serde_json::to_writer(&mut writer, &self.projected())?;
        }
        writer.write_all(b"\n")
    }
}

/// Include the newline in the inline threshold without encoding a whole large
/// record. Small eligible records still need only one serialization.
#[derive(Default)]
pub(super) struct InlineRolloutLine {
    pub(super) bytes: Vec<u8>,
    pub(super) limit_reached: bool,
}

impl Write for InlineRolloutLine {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.limit_reached
            || bytes.len() >= crate::payload_artifact::INLINE_BYTES - self.bytes.len()
        {
            self.limit_reached = true;
            return Err(IoError::new(ErrorKind::WriteZero, "rollout inline limit reached"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl JsonlWriter {
    pub(super) async fn encode_rollout_items(
        &self,
        rollout_items: &[&CapturedRolloutItem],
    ) -> std::io::Result<Vec<u8>> {
        self.encode_with_revision(rollout_items, None).await.map(|(bytes, _)| bytes)
    }

    pub(super) async fn encode_with_revision(
        &self,
        rollout_items: &[&CapturedRolloutItem],
        revision: Option<crate::diagnostic_revision::Revision>,
    ) -> std::io::Result<(Vec<u8>, Option<crate::diagnostic_revision::Revision>)> {
        // Cloning the descriptors shares admitted bodies and their permits.
        // Keep one blocking job per batch, including normal inline records;
        // their JSON encoding can be as expensive as a detached payload.
        let items = rollout_items.iter().map(|item| (**item).clone()).collect::<Vec<_>>();
        let path = self.path.clone();
        let custody = (
            Arc::clone(&self._payload_sync_owner),
            Arc::clone(&self._append_lock),
            Arc::clone(&self._payload_retention),
        );
        tokio::task::spawn_blocking(move || {
            let _custody = custody;
            let bytes = Self::encode_rollout_items_blocking(&path, &items)?;
            let revision = revision.and_then(|revision| revision.append(&bytes));
            Ok((bytes, revision))
        })
        .await
        .map_err(IoError::other)?
    }

    fn encode_rollout_items_blocking(
        path: &Path,
        rollout_items: &[CapturedRolloutItem],
    ) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        for captured in rollout_items {
            let item = match &captured.item {
                CapturedRolloutPayload::Canonical(item) => item,
                CapturedRolloutPayload::Artifact(artifact) => {
                    bytes.extend_from_slice(&artifact.line);
                    continue;
                }
            };
            let mut line = RolloutLineRef::new(item, captured.captured_at)?;
            line.diagnostic_origin = captured.diagnostic_origin.as_deref();
            let known_large_body = crate::payload_artifact::is_large_turn_diff(item)
                || crate::payload_artifact::is_large_validation_context(item);
            let has_large_command_stdout = matches!(
                item.as_ref(),
                RolloutItem::EventMsg(codex_protocol::protocol::EventMsg::ItemCompleted(event))
                    if matches!(
                        &event.item,
                        codex_protocol::items::TurnItem::CommandExecution(command)
                            if command.stdout.as_ref().is_some_and(|stdout| stdout.len() >= crate::payload_artifact::INLINE_BYTES)
                    )
            );
            if has_large_command_stdout || !crate::payload_artifact::is_artifact_candidate(item) {
                line.write_jsonl(&mut bytes)?;
                continue;
            }
            let stream_replay = line.diagnostic_origin.is_none()
                && matches!(item.as_ref(), RolloutItem::ContextReplay { .. });
            // JSON encoding cannot shrink a captured request string. Avoid
            // buffering the flattened replay payload just to hit the inline limit.
            let known_large_replay = stream_replay
                && matches!(
                    item.as_ref(),
                    RolloutItem::ContextReplay { capture, .. }
                        if capture.get("logical_request_json").and_then(Value::as_str)
                            .is_some_and(|request| request.len() >= crate::payload_artifact::INLINE_BYTES)
                );
            let stream_body = line.diagnostic_origin.is_none()
                && (stream_replay
                    || matches!(item.as_ref(), RolloutItem::SessionDiagnostics(_))
                    || known_large_body
                    || crate::payload_artifact::is_file_change_record(item));
            if !known_large_replay && !known_large_body {
                let mut inline = InlineRolloutLine::default();
                let serialized = line.write_jsonl(&mut inline);
                if !inline.limit_reached {
                    serialized?;
                    bytes.extend_from_slice(&inline.bytes);
                    continue;
                }
            }
            // Stream the canonical body rather than materializing a JSON
            // tree. Keep the envelope path for diagnostic origins.
            let stored = if stream_body {
                crate::payload_artifact::store_replay(
                    path,
                    item,
                    line.timestamp.clone(),
                    line.format_version,
                )
                .map(Some)
            } else {
                serde_json::to_value(line.projected())
                    .map_err(IoError::other)
                    .and_then(|value| crate::payload_artifact::store_value(path, item, value))
            };
            match stored {
                Ok(Some(stored)) => bytes.extend_from_slice(&stored),
                Ok(None) => line.write_jsonl(&mut bytes)?,
                Err(error) => {
                    tracing::warn!(target: super::LOG_TARGET, %error, "retaining rollout payload inline because artifact storage failed");
                    line.write_jsonl(&mut bytes)?;
                }
            }
        }
        Ok(bytes)
    }
}

pub(super) fn timestamp_not_formatted(error: time::error::Format) -> IoError {
    IoError::other(format!("failed to format timestamp: {error}"))
}

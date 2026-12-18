use super::TurnRequestProcessor;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::CodexThread;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::TurnStartParams;
use crate::request_processors::internal_error;
use indexmap::IndexMap;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

fn canonicalize_task_fingerprint_json(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                canonicalize_task_fingerprint_json(value);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                canonicalize_task_fingerprint_json(value);
            }
            let mut entries = std::mem::take(values).into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            values.extend(entries);
        }
        _ => {}
    }
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        Digest::update(&mut self.0, buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn preserve_local_turn_request_digest(request: &mut Value) {
    // Before selection was removed, omitting it serialized as null in the
    // durable input receipt fingerprint. Retain those receipts across upgrades.
    // This is hash-format padding only; the decoded request has no such field.
    if let Value::Object(request) = request {
        request.insert("environments".to_string(), Value::Null);
    }
}

/// The request as sent, without the per-send clientUserMessageId.
fn canonical_turn_request(params: &TurnStartParams) -> Value {
    let mut request = serde_json::to_value(params).unwrap_or(Value::Null);
    if let Value::Object(request) = &mut request {
        request.remove("clientUserMessageId");
    }
    preserve_local_turn_request_digest(&mut request);
    canonicalize_task_fingerprint_json(&mut request);
    request
}

fn sha256_json(value: &Value) -> Option<String> {
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(hex::encode(writer.0.finalize()))
}

/// What one turn/start asked for on its thread: the request and its mapped
/// additional context, without thread settings, so a re-send still matches
/// after the first start has changed those settings.
fn turn_request_identity(
    request_sha256: &str,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Option<String> {
    let context = serde_json::to_value(additional_context).ok()?;
    Some(format!("{request_sha256}.{}", sha256_json(&context)?))
}

/// Returns (task fingerprint, sha256 of the request alone).
fn normalized_task_fingerprint(
    params: &TurnStartParams,
    workspace_identity: &str,
    settings_identity: &str,
) -> Option<(String, String)> {
    let request = canonical_turn_request(params);
    normalized_task_fingerprint_pair(&request, workspace_identity, settings_identity)
}

fn normalized_task_fingerprint_pair(
    request: &Value,
    workspace: &str,
    settings: &str,
) -> Option<(String, String)> {
    use std::io::Write;

    struct Both<'a> {
        request: Sha256,
        envelope: &'a mut Sha256Writer,
    }
    impl Write for Both<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Digest::update(&mut self.request, bytes);
            self.envelope.write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut envelope = Sha256Writer(Sha256::new());
    // This order is part of the existing task fingerprint encoding.
    envelope.write_all(b"{\"request\":").ok()?;
    let mut both = Both {
        request: Sha256::new(),
        envelope: &mut envelope,
    };
    serde_json::to_writer(&mut both, request).ok()?;
    let request_hash = both.request.finalize();
    envelope.write_all(b",\"workspace\":").ok()?;
    serde_json::to_writer(&mut envelope, workspace).ok()?;
    envelope.write_all(b",\"settings\":").ok()?;
    serde_json::to_writer(&mut envelope, settings).ok()?;
    envelope.write_all(b"}").ok()?;
    Some((hex::encode(envelope.0.finalize()), hex::encode(request_hash)))
}

fn task_workspace_identity(
    params: &TurnStartParams,
    fallback_cwd: &AbsolutePathBuf,
    fallback_roots: &[AbsolutePathBuf],
) -> String {
    let effective_cwd = params
        .cwd
        .as_ref()
        .and_then(|cwd| AbsolutePathBuf::from_absolute_path(cwd).ok())
        .map(|cwd| format!("{cwd:?}"))
        .unwrap_or_else(|| format!("{fallback_cwd:?}"));
    let effective_roots = params
        .runtime_workspace_roots
        .as_deref()
        .unwrap_or(fallback_roots);
    format!("cwd={effective_cwd};roots={effective_roots:?}")
}

pub(super) fn submission_fingerprint(
    params: &TurnStartParams,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Result<String, JSONRPCErrorError> {
    let mut value = serde_json::to_value((params, additional_context))
        .map_err(|error| internal_error(format!("failed to fingerprint input: {error}")))?;
    if let Some(request) = value.get_mut(0) {
        preserve_local_turn_request_digest(request);
    }
    canonicalize_task_fingerprint_json(&mut value);
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, &value).map_err(|error| internal_error(error.to_string()))?;
    Ok(hex::encode(writer.0.finalize()))
}

pub(super) fn resend_identity(
    params: &TurnStartParams,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Option<String> {
    sha256_json(&canonical_turn_request(params))
        .and_then(|request| turn_request_identity(&request, additional_context))
}

impl TurnRequestProcessor {
    pub(super) async fn turn_task_fingerprint(
        params: &TurnStartParams,
        thread: &CodexThread,
        additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
    ) -> Option<(String, String)> {
        let snapshot = thread.config_snapshot().await;
        let workspace_identity =
            task_workspace_identity(params, snapshot.cwd(), &snapshot.workspace_roots);
        let settings_identity = serde_json::json!({
            "additionalContext": additional_context.iter().map(|(source, entry)| {
                (source, &entry.value, format!("{:?}", entry.kind))
            }).collect::<Vec<_>>(),
            "developerInstructions": snapshot.developer_instructions,
            "model": snapshot.model,
            "modelProviderId": OPENAI_PROVIDER_ID,
            "serviceTier": snapshot.service_tier,
            "approvalPolicy": format!("{:?}", snapshot.approval_policy),
            "permissionProfile": format!("{:?}", snapshot.permission_profile),
            "activePermissionProfile": format!("{:?}", snapshot.active_permission_profile),
            "windowsSandboxLevel": format!("{:?}", snapshot.windows_sandbox_level),
            // Preserve the legacy fingerprint of durable threads.
            "ephemeral": false,
            "reasoningEffort": format!("{:?}", snapshot.reasoning_effort),
            "reasoningSummary": format!("{:?}", snapshot.reasoning_summary),
            "personality": format!("{:?}", snapshot.personality),
        })
        .to_string();
        let (task, request) =
            normalized_task_fingerprint(params, &workspace_identity, &settings_identity)?;
        Some((task, turn_request_identity(&request, additional_context)?))
    }
}

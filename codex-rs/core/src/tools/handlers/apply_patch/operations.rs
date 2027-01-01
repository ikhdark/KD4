//! Durable receipts owned by the dedicated patch handler. A pending record is
//! deliberately not retryable: a lost observer is not evidence of no mutation.
use crate::FunctionCallError;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_apply_patch::BEGIN_PATCH_MARKER;
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const OPERATION_ID_HEADER: &str = "*** Operation ID: ";
const CHECKPOINT_OVER_RETENTION_BOUND: &str =
    "Native patch checkpoint exceeds its retention bound; do not reapply.";
const RECEIPT_REFERENCE_OVER_JOURNAL_BOUND: &str =
    "Patch receipt reference exceeds the journal bound; do not reapply.";
const MAX_JOURNAL_BYTES: usize = 64 * 1024 * 1024;
const INLINE_RECEIPT_INTEGRITY: &str = "receipt_sha256";
const INLINE_RECEIPT_SEAL_BYTES: usize = 1 + 2 + INLINE_RECEIPT_INTEGRITY.len() + 1 + 2 + 64;
const TERMINAL_INTEGRITY: &str = "sha256-v1";
const NATIVE_RECEIPT_BOUNDARY: &str = "native_patch_settlement";
const RECEIPT_STORAGE: &str = "owned-sha256-v1";
// Disjoint from the process-scoped "<approval UUID>:<runtime>" owner IDs.
const LOCAL_RECEIPT_OWNER: &str = "local-filesystem-v1";
const OWNER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

fn checkpoint_unconfirmed(e: impl std::fmt::Display) -> String {
    format!("Native patch checkpoint could not be confirmed: {e}. Do not reapply.")
}

fn patch_operation_unrecoverable(id: impl std::fmt::Display, e: impl std::fmt::Display) -> String {
    format!("Cannot recover patch operation {id}: {e}")
}

fn patch_operation_owned_by_live_task(id: impl std::fmt::Display) -> String {
    format!("Patch operation {id} still runs in another call. Do not submit it again; its own call returns the result.")
}

fn patch_reservation_incomplete(id: impl std::fmt::Display) -> String {
    format!(
        "Patch operation {id} has an incomplete reservation. Do not reapply."
    )
}

fn patch_operation_id_rebound(id: impl std::fmt::Display) -> String {
    format!(
        "Operation ID {id} is already bound to a different patch, guards or execution scope. Conflicting reuse was rejected; the original operation is unchanged."
    )
}

fn checkpoint_unreadable(error: impl std::fmt::Display) -> String {
    format!("Cannot read native patch checkpoint: {error}. Do not reapply.")
}

fn patch_effects_unknown(id: impl std::fmt::Display) -> String {
    format!(
        "Patch operation {id} has a durable pending reservation but no terminal receipt. Its effects are unknown; reconcile through the mutation owner, never apply it again."
    )
}

fn checkpoint_not_opened(error: impl std::fmt::Display) -> String {
    format!("Cannot open native patch checkpoint: {error}. Do not reapply.")
}

fn receipt_payload_unrecoverable(e: impl std::fmt::Display) -> String {
    format!("Cannot recover patch receipt payload: {e}. Do not reapply.")
}

fn receipt_payload_unreadable(e: impl std::fmt::Display) -> String {
    format!("Cannot read patch receipt payload: {e}. Do not reapply.")
}

fn receipt_publication_unconfirmed(e: impl std::fmt::Display) -> String {
    format!("Patch settled but durable receipt publication was not confirmed: {e}. Do not reapply; recover the same operation identity.")
}

pub(in crate::tools::handlers) struct Binding {
    patch: String,
    environments: Vec<Value>,
}

pub(in crate::tools::handlers) fn binding(patch: String, snapshot: &TurnEnvironmentSnapshot) -> Binding {
    // Keep the current sealed journal binding for a ready local workspace.
    // Its stable owner supports recovery across restart without accepting
    // historical bindings to a different execution owner.
    let environments = snapshot
        .primary()
        .map(|workspace| {
            json!({"id": codex_protocol::items::LOCAL_ENVIRONMENT_ID, "owner": LOCAL_RECEIPT_OWNER, "cwd": workspace.cwd()})
        })
        .into_iter()
        .collect();
    Binding { patch, environments }
}

pub(in crate::tools::handlers) enum Admission {
    New(Operation),
    Recovered(Value),
}

pub(in crate::tools::handlers) struct Operation {
    journal: File,
    reservation_bytes: usize,
    journal_key: String,
    payload_path: PathBuf,
    checkpoint_path: PathBuf,
    checkpoint_seal_key: String,
}

#[derive(Clone, Debug)]
pub(crate) struct NativeCheckpoint {
    path: PathBuf,
    seal_key: String,
    operation_id: String,
}

impl NativeCheckpoint {
    pub(crate) async fn publish(
        &self,
        output: &str,
        applied: bool,
        delta: &codex_apply_patch::AppliedPatchDelta,
        failure: Option<codex_protocol::tool_failure::ToolFailure>,
    ) -> Result<(), FunctionCallError> {
        let mut receipt = crate::tools::context::ApplyPatchToolOutput::from_delta(
            output.to_owned(), applied, delta, self.operation_id.clone(),
        );
        if let Some(failure) = failure {
            receipt = receipt.with_failure(failure);
        }
        let mut receipt = receipt.structured_result();
        receipt["receipt_boundary"] = json!(NATIVE_RECEIPT_BOUNDARY);
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.store(&receipt)).await
            .map_err(|error| unknown(format!("Native patch checkpoint owner failed: {error}")))?
    }

    fn store(self, receipt: &Value) -> Result<(), FunctionCallError> {
        let mut bytes = serde_json::to_vec(receipt).map_err(|error| unknown(error.to_string()))?;
        seal_inline_receipt(&mut bytes, &self.seal_key)?;
        if bytes.len() >= MAX_JOURNAL_BYTES {
            return Err(unknown(CHECKPOINT_OVER_RETENTION_BOUND));
        }
        let parent = self.path.parent().ok_or_else(receipt_identity_error)?;
        let failed = |e| unknown(checkpoint_unconfirmed(&e));
        let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(failed)?;
        temporary.write_all(&bytes).and_then(|()| temporary.as_file().sync_all())
            .map_err(failed)?;
        temporary.persist_noclobber(&self.path).map_err(|error| failed(error.error))?;
        Ok(())
    }
}


fn unknown(message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::new(ToolFailureCode::UncertainEffects, message))
}

/// Separate the operation ID from the native patch envelope without changing hunk contents.
pub(in crate::tools::handlers) fn split(input: &str) -> Result<(Option<String>, String), FunctionCallError> {
    // The patch parser trims leading whitespace, so a nested call may send it
    // before the envelope; headers must still be recognised there.
    let mut lines = input.trim_start().split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Ok((None, input.into()));
    };
    let Some(second) = lines.next() else {
        return Ok((None, input.into()));
    };
    if first.trim_end_matches(['\r', '\n']) != BEGIN_PATCH_MARKER {
        return Ok((None, input.into()));
    }
    let declaration = second
        .trim_end_matches(['\r', '\n'])
        .strip_prefix(OPERATION_ID_HEADER);
    if let Some(id) = declaration
        && (id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)))
    {
        return Err(FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::InvalidInput,
            "Operation ID must be 1..128 ASCII letters, digits, -, _, . or :.",
        )));
    }
    let next = if declaration.is_some() { lines.next() } else { Some(second) };
    let mut patch = first.to_string();
    if let Some(next) = next {
        patch.push_str(next);
    }
    patch.extend(lines);
    Ok((declaration.map(str::to_owned), patch))
}

pub(in crate::tools::handlers) fn with_id(input: &str, id: Option<&str>) -> Result<String, FunctionCallError> {
    let (updated_id, patch) = split(input)?;
    if updated_id
        .as_deref()
        .is_some_and(|updated| Some(updated) != id)
    {
        return Err(FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::InvalidInput,
            "A patch hook cannot replace the declared operation identity.",
        )));
    }
    match id {
        Some(id) => {
            let (first, rest) = patch
                .split_once('\n')
                .ok_or_else(|| unknown("Hook returned an invalid patch envelope"))?;
            Ok(format!("{first}\n{OPERATION_ID_HEADER}{id}\n{rest}"))
        }
        None => Ok(patch),
    }
}

pub(in crate::tools::handlers) fn begin(
    home: &Path,
    thread: &str,
    id: &str,
    binding: Binding,
) -> Result<Admission, FunctionCallError> {
    // This namespace is scoped to the originating thread and Codex home. Never
    // derive a target path from model-controlled operation text.
    let key = hex::encode(Sha256::digest(
        serde_json::to_vec(&(thread, id)).map_err(|e| unknown(e.to_string()))?,
    ));
    let directory = home.join("patch-operations-v1");
    std::fs::create_dir_all(&directory)
        .map_err(|e| unknown(format!("Patch receipt directory unavailable: {e}")))?;
    let path = directory.join(&key);
    let payload_path = path.with_extension("receipt-v1");
    let checkpoint_path = path.with_extension("native-v1");
    let patch = mutation_binding_text(&binding.patch)?;

    let open = || OpenOptions::new().read(true).append(true).open(&path);
    let mut file = match open() {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Initialize and lock the unpublished inode. Another opener can
            // never find the name before the full reservation is present.
            let digest = normalized_binding_hash(id, &patch, &binding.environments)?;
            let checkpoint_seal_key = native_receipt_key(&key, &digest);
            let reservation = json!({
                "version":3, "operation_id":id, "binding_sha256":digest,
                "terminal_integrity":TERMINAL_INTEGRITY,
            });
            let mut bytes = serde_json::to_vec(&reservation).map_err(|e| unknown(e.to_string()))?;
            bytes.push(b'\n');
            let mut temporary = tempfile::NamedTempFile::new_in(&directory)
                .map_err(|e| unknown(format!("Cannot reserve patch operation {id}: {e}")))?;
            temporary.as_file().try_lock()
                .map_err(std::io::Error::from)
                .and_then(|()| temporary.write_all(&bytes))
                .and_then(|()| temporary.as_file().sync_all())
                .map_err(|e| unknown(format!("Patch operation reservation was not durably confirmed: {e}")))?;
            match temporary.persist_noclobber(&path) {
                Ok(file) => {
                    return Ok(Admission::New(Operation {
                        journal: file,
                        reservation_bytes: bytes.len(),
                        journal_key: key,
                        payload_path,
                        checkpoint_path,
                        checkpoint_seal_key,
                    }));
                }
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    open().map_err(|e| unknown(patch_operation_unrecoverable(id, &e)))?
                }
                Err(error) => return Err(unknown(format!("Cannot publish patch operation {id}: {error}"))),
            }
        }
        Err(error) => return Err(unknown(patch_operation_unrecoverable(id, &error))),
    };
    // The owner holds the lock until its receipt is written: wait for that receipt.
    let waited = std::time::Instant::now();
    while file.try_lock().is_err() {
        if waited.elapsed() >= OWNER_WAIT {
            return Err(unknown(patch_operation_owned_by_live_task(id)));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // The reservation must be complete. A single interrupted terminal append
    // can use the independently published native checkpoint, never the torn
    // bytes; do not rewrite either historical record during lookup.
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_JOURNAL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| unknown(format!("Cannot read patch receipt: {e}")))?;
    let reservation_end = bytes.iter().position(|byte| *byte == b'\n')
        .filter(|_| bytes.len() <= MAX_JOURNAL_BYTES)
        .ok_or_else(|| unknown(patch_reservation_incomplete(id)))?;
    let (reservation, tail) = (&bytes[..reservation_end], &bytes[reservation_end + 1..]);
    let torn_terminal = !tail.is_empty() && !tail.ends_with(b"\n");
    if torn_terminal && tail.contains(&b'\n') {
        return Err(receipt_identity_error());
    }
    let mut records = tail.split(|b| *b == b'\n').filter(|line| !line.is_empty());
    let mut original: Value =
        serde_json::from_slice(reservation).map_err(|e| {
            unknown(format!(
                "Patch operation {id} has an unreadable reservation: {e}"
            ))
        })?;
    if original
        .as_object_mut()
        .and_then(|value| value.remove("terminal_integrity"))
        .as_ref()
        != Some(&json!(TERMINAL_INTEGRITY))
    {
        return Err(receipt_identity_error());
    }
    let digest = normalized_binding_hash(id, &patch, &binding.environments)?;
    let matches = original == json!({"version":3, "operation_id":id, "binding_sha256":digest});
    if !matches {
        return Err(FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::InvalidInput,
            patch_operation_id_rebound(id),
        )));
    }
    let terminal_bytes = match (!torn_terminal).then(|| records.next()).flatten() {
        Some(bytes) => bytes,
        None => match File::open(checkpoint_path) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_JOURNAL_BYTES as u64).read_to_end(&mut bytes)
                    .map_err(|error| unknown(checkpoint_unreadable(&error)))?;
                if bytes.len() >= MAX_JOURNAL_BYTES {
                    return Err(receipt_identity_error());
                }
                let mut receipt: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| receipt_identity_error())?;
                let digest = original["binding_sha256"].as_str().ok_or_else(receipt_identity_error)?;
                verify_inline_receipt(&mut receipt, &bytes, &native_receipt_key(&key, digest))?;
                if receipt["operation_id"] != id
                    || !receipt["success"].is_boolean()
                    || receipt["receipt_boundary"] != NATIVE_RECEIPT_BOUNDARY
                {
                    return Err(receipt_identity_error());
                }
                return Ok(Admission::Recovered(receipt));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(unknown(patch_effects_unknown(id)));
            }
            Err(error) => return Err(unknown(checkpoint_not_opened(&error))),
        },
    };
    let receipt: Value = serde_json::from_slice(terminal_bytes)
        .map_err(|e| unknown(format!("Patch receipt is incomplete: {e}")))?;
    if records.next().is_some() || receipt["operation_id"] != id {
        return Err(receipt_identity_error());
    }
    let mut receipt = receipt;
    if receipt.get(INLINE_RECEIPT_INTEGRITY).is_some() {
        verify_inline_receipt(&mut receipt, terminal_bytes, &key)?;
    } else if receipt["receipt_storage"] == RECEIPT_STORAGE {
        receipt = read_receipt_payload(&payload_path, &receipt)?;
    } else {
        return Err(receipt_identity_error());
    }
    if !receipt["success"].is_boolean() || receipt["operation_id"] != id {
        return Err(receipt_identity_error());
    }
    Ok(Admission::Recovered(receipt))
}

fn mutation_binding_text(input: &str) -> Result<std::borrow::Cow<'_, str>, FunctionCallError> {
    let trimmed = input.trim_start();
    let mut lines = trimmed.lines();
    if lines.next() == Some(BEGIN_PATCH_MARKER) && let Some(second) = lines.next() {
        if second.starts_with(OPERATION_ID_HEADER) {
            return split(input).map(|(_, patch)| std::borrow::Cow::Owned(patch));
        }
        return Ok(std::borrow::Cow::Borrowed(trimmed));
    }
    Ok(std::borrow::Cow::Borrowed(input))
}

fn normalized_binding_hash(id: &str, patch: &str, environments: &[Value]) -> Result<String, FunctionCallError> {
    let mut hasher = Sha256::new();
    // Envelope identity is separate. Keep every executable byte and the
    // exact environment scope in the binding.
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), &(3, id, patch, environments))
        .map_err(|error| unknown(error.to_string()))?;
    Ok(hex::encode(hasher.finalize()))
}

fn receipt_identity_error() -> FunctionCallError {
    unknown("Patch operation receipt failed identity verification; do not replay.")
}

fn read_receipt_payload(path: &Path, reference: &Value) -> Result<Value, FunctionCallError> {
    let length = reference["length"]
        .as_u64()
        .filter(|length| *length > 0 && *length < u64::MAX)
        .ok_or_else(receipt_identity_error)?;
    let digest = reference["sha256"].as_str().ok_or_else(receipt_identity_error)?;
    let file = File::open(path)
        .map_err(|e| unknown(receipt_payload_unrecoverable(&e)))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file() && metadata.len() == length) {
        return Err(receipt_identity_error());
    }
    let mut bytes = Vec::new();
    file.take(length + 1).read_to_end(&mut bytes)
        .map_err(|e| unknown(receipt_payload_unreadable(&e)))?;
    if bytes.len() as u64 != length || hex::encode(Sha256::digest(&bytes)) != digest {
        return Err(receipt_identity_error());
    }
    serde_json::from_slice(&bytes).map_err(|e| unknown(format!("Patch receipt payload is incomplete: {e}")))
}

fn inline_receipt_suffix(seal: &str) -> String {
    format!(r#","{INLINE_RECEIPT_INTEGRITY}":"{seal}"}}"#)
}

// Bind the terminal payload to the journal's thread/operation namespace.
// This is not an authenticity claim.
fn inline_receipt_sha256(key: &str, payload: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"patch-inline-receipt-v1\0");
    digest.update(key.as_bytes());
    digest.update(payload);
    hex::encode(digest.finalize())
}

fn native_receipt_key(journal_key: &str, binding_digest: &str) -> String {
    format!("native-v1:{journal_key}:{binding_digest}")
}

fn verify_inline_receipt(receipt: &mut Value, bytes: &[u8], key: &str) -> Result<(), FunctionCallError> {
    let seal = receipt.as_object_mut().and_then(|value| value.remove(INLINE_RECEIPT_INTEGRITY))
        .ok_or_else(receipt_identity_error)?;
    let seal = seal.as_str().filter(|seal| seal.len() == 64).ok_or_else(receipt_identity_error)?;
    let suffix = inline_receipt_suffix(seal);
    let payload = bytes.strip_suffix(suffix.as_bytes()).ok_or_else(receipt_identity_error)?;
    if seal != inline_receipt_sha256(key, payload) {
        return Err(receipt_identity_error());
    }
    Ok(())
}

fn seal_inline_receipt(bytes: &mut Vec<u8>, key: &str) -> Result<(), FunctionCallError> {
    if bytes.pop() != Some(b'}') {
        return Err(receipt_identity_error());
    }
    let seal = inline_receipt_sha256(key, bytes);
    bytes.extend_from_slice(inline_receipt_suffix(&seal).as_bytes());
    Ok(())
}

impl Operation {
    pub(in crate::tools::handlers) fn native_checkpoint(&self, operation_id: String) -> NativeCheckpoint {
        NativeCheckpoint {
            path: self.checkpoint_path.clone(),
            seal_key: self.checkpoint_seal_key.clone(),
            operation_id,
        }
    }

    pub(in crate::tools::handlers) fn finish(mut self, receipt: &Value) -> Result<(), FunctionCallError> {
        let mut bytes = serde_json::to_vec(receipt).map_err(|e| unknown(e.to_string()))?;
        let unconfirmed = |e| unknown(receipt_publication_unconfirmed(&e));
        if bytes.len().saturating_add(INLINE_RECEIPT_SEAL_BYTES)
            >= MAX_JOURNAL_BYTES - self.reservation_bytes
        {
            // The owner holds the journal lock throughout both writes. The
            // reference is never published before its complete payload.
            codex_file_system::write_bytes_atomically(&self.payload_path, &bytes)
                .map_err(unconfirmed)?;
            bytes = serde_json::to_vec(&json!({
                "receipt_storage": RECEIPT_STORAGE,
                "operation_id": receipt["operation_id"],
                "length": bytes.len(),
                "sha256": hex::encode(Sha256::digest(&bytes)),
            })).map_err(|e| unknown(e.to_string()))?;
        } else {
            seal_inline_receipt(&mut bytes, &self.journal_key)?;
        }
        if bytes.len() >= MAX_JOURNAL_BYTES - self.reservation_bytes {
            return Err(unknown(RECEIPT_REFERENCE_OVER_JOURNAL_BOUND));
        }
        bytes.push(b'\n');
        self.journal.write_all(&bytes).and_then(|()| self.journal.sync_all())
            .map_err(unconfirmed)?;
        // The ordinary receipt has priority, including after a crash here.
        if let Err(error) = std::fs::remove_file(&self.checkpoint_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(target: "codex_core::tools::handlers::apply_patch_operations", %error, "could not retire superseded native patch checkpoint");
        }
        Ok(())
    }
}

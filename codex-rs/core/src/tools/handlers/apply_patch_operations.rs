//! Durable receipts owned by the dedicated patch handler. A pending record is
//! deliberately not retryable: a lost observer is not evidence of no mutation.
use crate::FunctionCallError;
use crate::environment_selection::TurnEnvironmentSnapshot;
use codex_protocol::tool_failure::{ToolFailure, ToolFailureCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAX_JOURNAL_BYTES: usize = 64 * 1024 * 1024;
const INLINE_RECEIPT_INTEGRITY: &str = "receipt_sha256";
const INLINE_RECEIPT_SEAL_BYTES: usize = 1 + 2 + INLINE_RECEIPT_INTEGRITY.len() + 1 + 2 + 64;
const RECEIPT_STORAGE: &str = "owned-sha256-v1";
// Disjoint from the process-scoped "<approval UUID>:<runtime>" owner IDs.
const LOCAL_RECEIPT_OWNER: &str = "local-filesystem-v1";

pub(super) struct Binding {
    patch: String,
    environments: Vec<Value>,
    legacy_environments: Option<Vec<Value>>,
}

pub(super) fn binding(patch: String, snapshot: &TurnEnvironmentSnapshot) -> Binding {
    let environments = &snapshot.turn_environments;
    let mut scope = environments
        .iter()
        .map(|e| json!({"id": e.environment_id, "owner": e.owner_id(), "cwd": e.cwd()}))
        .collect::<Vec<_>>();
    // Only a fully known native-local scope can outlive its approval owners.
    // Keep the exact sampled IDs, order and absolute cwd URIs. For remote,
    // mixed or incomplete scopes, preserve the prior runtime-owner binding.
    let durable_local = snapshot.starting.is_empty()
        && !environments.is_empty()
        && environments.iter().all(|e| {
            !e.environment.is_remote() && e.runtime.is_none() && e.cwd().to_abs_path().is_ok()
        });
    let legacy_environments = durable_local.then(|| {
        let legacy = scope.clone();
        for environment in &mut scope {
            environment["owner"] = json!(LOCAL_RECEIPT_OWNER);
        }
        legacy
    });
    Binding {
        patch,
        environments: scope,
        legacy_environments,
    }
}

pub(super) enum Admission {
    New(Operation),
    Recovered(Value),
}

pub(super) struct Operation {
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
        environment: &str,
        failure: Option<codex_protocol::tool_failure::ToolFailure>,
    ) -> Result<(), FunctionCallError> {
        let mut receipt = crate::tools::context::ApplyPatchToolOutput::from_delta(
            output.to_owned(), applied, delta, self.operation_id.clone(), Some(environment.to_owned()),
        );
        if let Some(failure) = failure {
            receipt = receipt.with_failure(failure);
        }
        let mut receipt = receipt.structured_result();
        receipt["receipt_boundary"] = json!("native_patch_settlement");
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.store(&receipt)).await
            .map_err(|error| unknown(format!("Native patch checkpoint owner failed: {error}")))?
    }

    fn store(self, receipt: &Value) -> Result<(), FunctionCallError> {
        let bytes = sealed_inline_receipt(receipt, &self.seal_key)?;
        if bytes.len() >= MAX_JOURNAL_BYTES {
            return Err(unknown("Native patch checkpoint exceeds its retention bound; do not reapply."));
        }
        let parent = self.path.parent().ok_or_else(receipt_identity_error)?;
        let failed = |e| unknown(format!("Native patch checkpoint could not be confirmed: {e}. Do not reapply."));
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

/// Dedicated-tool headers are not part of the standalone/shell patch language.
/// Strip only envelope headers, never hunk contents.
pub(super) fn split(input: &str) -> Result<(Option<String>, String), FunctionCallError> {
    // The patch parser trims leading whitespace, so a nested call may send it
    // before the envelope; headers must still be recognised there.
    let mut lines = input.trim_start().split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Ok((None, input.into()));
    };
    let Some(second) = lines.next() else {
        return Ok((None, input.into()));
    };
    if first.trim_end_matches(['\r', '\n']) != "*** Begin Patch" {
        return Ok((None, input.into()));
    }
    let declaration = second
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("*** Operation ID: ");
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
    // Ignore the retired metadata so older clients can recover by operation ID.
    if let Some(next) = next
        && !next.starts_with("*** Evidence Review:")
    {
        patch.push_str(next);
    }
    patch.extend(lines);
    Ok((declaration.map(str::to_owned), patch))
}

pub(super) fn with_id(input: &str, id: Option<&str>) -> Result<String, FunctionCallError> {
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
            Ok(format!("{first}\n*** Operation ID: {id}\n{rest}"))
        }
        None => Ok(patch),
    }
}

pub(super) fn begin(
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
                "terminal_integrity":"sha256-v1",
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
                    open().map_err(|e| unknown(format!("Cannot recover patch operation {id}: {e}")))?
                }
                Err(error) => return Err(unknown(format!("Cannot publish patch operation {id}: {error}"))),
            }
        }
        Err(error) => return Err(unknown(format!("Cannot recover patch operation {id}: {error}"))),
    };
    file.try_lock().map_err(|_| unknown(format!("Patch operation {id} is owned by a live mutation task. Recover this identity after its owner settles; do not submit another patch.")))?;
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
        .ok_or_else(|| unknown(format!(
            "Patch operation {id} has an incomplete reservation. Do not reapply."
        )))?;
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
    let require_seal = match original.as_object_mut()
        .and_then(|value| value.remove("terminal_integrity"))
    {
        Some(value) if value == "sha256-v1" => true,
        Some(_) => return Err(receipt_identity_error()),
        None => false,
    };
    let mut matches = reservation_matches(id, &original, &binding.patch, &patch, &binding.environments)?;
    if !matches && let Some(legacy_environments) = &binding.legacy_environments {
        // No provenance conversion: a legacy ":local" suffix is also used
        // when a remote runtime is absent, and a v2 digest hides the scope
        // entirely. Match legacy records only against the full current
        // ephemeral ownership identity, for both reservation formats.
        matches = reservation_matches(id, &original, &binding.patch, &patch, legacy_environments)?;
    }
    if !matches {
        return Err(FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::InvalidInput,
            format!(
                "Operation ID {id} is already bound to a different patch, guards or execution scope. Conflicting reuse was rejected; the original operation is unchanged."
            ),
        )));
    }
    let terminal_bytes = match (!torn_terminal).then(|| records.next()).flatten() {
        Some(bytes) => bytes,
        None => match File::open(checkpoint_path) {
            Ok(file) => {
                if !require_seal {
                    return Err(receipt_identity_error());
                }
                let mut bytes = Vec::new();
                file.take(MAX_JOURNAL_BYTES as u64).read_to_end(&mut bytes)
                    .map_err(|error| unknown(format!("Cannot read native patch checkpoint: {error}. Do not reapply.")))?;
                if bytes.len() >= MAX_JOURNAL_BYTES {
                    return Err(receipt_identity_error());
                }
                let mut receipt: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| receipt_identity_error())?;
                let digest = original["binding_sha256"].as_str().ok_or_else(receipt_identity_error)?;
                verify_inline_receipt(&mut receipt, &bytes, &native_receipt_key(&key, digest))?;
                if receipt["operation_id"] != id
                    || !receipt["success"].is_boolean()
                    || receipt["receipt_boundary"] != "native_patch_settlement"
                {
                    return Err(receipt_identity_error());
                }
                return Ok(Admission::Recovered(receipt));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(unknown(format!(
                    "Patch operation {id} has a durable pending reservation but no terminal receipt. Its effects are unknown; reconcile through the mutation owner, never apply it again."
                )));
            }
            Err(error) => return Err(unknown(format!("Cannot open native patch checkpoint: {error}. Do not reapply."))),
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
    } else if require_seal {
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
    if lines.next() == Some("*** Begin Patch") && let Some(second) = lines.next() {
        if second.starts_with("*** Operation ID: ") || second.starts_with("*** Evidence Review:") {
            return split(input).map(|(_, patch)| std::borrow::Cow::Owned(patch));
        }
        return Ok(std::borrow::Cow::Borrowed(trimmed));
    }
    Ok(std::borrow::Cow::Borrowed(input))
}

fn reservation_matches(
    id: &str,
    original: &Value,
    supplied: &str,
    patch: &str,
    environments: &[Value],
) -> Result<bool, FunctionCallError> {
    match original["version"].as_u64() {
        Some(1) => {
            if original["operation_id"] != id
                || original["binding"]["environments"].as_array().map(Vec::as_slice) != Some(environments)
            {
                return Ok(false);
            }
            let Some(prior) = original["binding"]["patch"].as_str() else { return Ok(false) };
            Ok(prior == supplied || mutation_binding_text(prior).is_ok_and(|prior| prior == patch))
        }
        Some(2) => {
            // Only journal recovery needs the legacy serialized object.
            for candidate in [supplied, patch] {
                let value = json!({"version":1, "operation_id":id,
                    "binding":{"patch":candidate, "environments":environments}});
                let bytes = serde_json::to_vec(&value).map_err(|e| unknown(e.to_string()))?;
                if *original == hashed_reservation(id, &bytes) {
                    return Ok(true);
                }
                if supplied == patch {
                    break;
                }
            }
            Ok(false)
        }
        Some(3) => {
            let digest = normalized_binding_hash(id, patch, environments)?;
            Ok(*original == json!({"version":3, "operation_id":id, "binding_sha256":digest}))
        }
        _ => Ok(false),
    }
}

fn normalized_binding_hash(id: &str, patch: &str, environments: &[Value]) -> Result<String, FunctionCallError> {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut hash = HashWriter(Sha256::new());
    // Envelope identity is separate. Keep every executable byte and the
    // exact environment scope in the binding.
    serde_json::to_writer(&mut hash, &(3, id, patch, environments))
        .map_err(|error| unknown(error.to_string()))?;
    Ok(hex::encode(hash.0.finalize()))
}

fn hashed_reservation(id: &str, serialized: &[u8]) -> Value {
    json!({
        "version": 2,
        "operation_id": id,
        "binding_sha256": hex::encode(Sha256::digest(serialized)),
    })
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
        .map_err(|e| unknown(format!("Cannot recover patch receipt payload: {e}. Do not reapply.")))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file() && metadata.len() == length) {
        return Err(receipt_identity_error());
    }
    let mut bytes = Vec::new();
    file.take(length + 1).read_to_end(&mut bytes)
        .map_err(|e| unknown(format!("Cannot read patch receipt payload: {e}. Do not reapply.")))?;
    if bytes.len() as u64 != length || hex::encode(Sha256::digest(&bytes)) != digest {
        return Err(receipt_identity_error());
    }
    serde_json::from_slice(&bytes).map_err(|e| unknown(format!("Patch receipt payload is incomplete: {e}")))
}

fn inline_receipt_suffix(seal: &str) -> String {
    format!(r#","{INLINE_RECEIPT_INTEGRITY}":"{seal}"}}"#)
}

// Bind the terminal payload to the journal's thread/operation namespace.
// Legacy unsealed records remain readable; this is not an authenticity claim.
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

fn sealed_inline_receipt(receipt: &Value, key: &str) -> Result<Vec<u8>, FunctionCallError> {
    let mut bytes = serde_json::to_vec(receipt).map_err(|error| unknown(error.to_string()))?;
    if bytes.pop() != Some(b'}') {
        return Err(receipt_identity_error());
    }
    let seal = inline_receipt_sha256(key, &bytes);
    bytes.extend_from_slice(inline_receipt_suffix(&seal).as_bytes());
    Ok(bytes)
}

impl Operation {
    pub(super) fn native_checkpoint(&self, operation_id: String) -> NativeCheckpoint {
        NativeCheckpoint {
            path: self.checkpoint_path.clone(),
            seal_key: self.checkpoint_seal_key.clone(),
            operation_id,
        }
    }

    pub(super) fn finish(mut self, receipt: &Value) -> Result<(), FunctionCallError> {
        let mut bytes = serde_json::to_vec(receipt).map_err(|e| unknown(e.to_string()))?;
        let unconfirmed = |e| unknown(format!("Patch settled but durable receipt publication was not confirmed: {e}. Do not reapply; recover the same operation identity."));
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
            if bytes.pop() != Some(b'}') {
                return Err(receipt_identity_error());
            }
            let seal = inline_receipt_sha256(&self.journal_key, &bytes);
            bytes.extend_from_slice(inline_receipt_suffix(&seal).as_bytes());
        }
        if bytes.len() >= MAX_JOURNAL_BYTES - self.reservation_bytes {
            return Err(unknown("Patch receipt reference exceeds the journal bound; do not reapply."));
        }
        bytes.push(b'\n');
        self.journal.write_all(&bytes).and_then(|()| self.journal.sync_all())
            .map_err(unconfirmed)?;
        // The ordinary receipt has priority, including after a crash here.
        if let Err(error) = std::fs::remove_file(&self.checkpoint_path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not retire superseded native patch checkpoint");
        }
        Ok(())
    }
}

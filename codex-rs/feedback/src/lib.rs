use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Write as _;
use std::io::Read;
use std::io::Write;
use std::io::{self};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use codex_login::AuthEnvTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use tracing_subscriber::fmt::writer::MakeWriter;

pub(crate) mod feedback_diagnostics;
mod auth_recovery;
mod capture;
mod sentry_upload;

pub use auth_recovery::emit_feedback_auth_recovery_tags;
pub use feedback_diagnostics::FEEDBACK_DIAGNOSTICS_ATTACHMENT_FILENAME;
pub use feedback_diagnostics::FeedbackDiagnostic;
pub use feedback_diagnostics::FeedbackDiagnostics;

/// Filename used for the redacted `codex doctor --json` feedback attachment.
pub const DOCTOR_REPORT_ATTACHMENT_FILENAME: &str = "codex-doctor-report.json";
/// Filename used for the Windows sandbox log feedback attachment.
pub const WINDOWS_SANDBOX_LOG_ATTACHMENT_FILENAME: &str = "windows-sandbox.log";
const DEFAULT_MAX_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
const TRUNCATION_MARKER_MAX_BYTES: usize = 96;
const MAX_ATTACHMENT_FILENAME_BYTES: usize = 1024;
const MAX_ATTACHMENT_CONTENT_TYPE_BYTES: usize = 256;
const FEEDBACK_TAGS_TARGET: &str = "feedback_tags";
const MAX_FEEDBACK_TAGS: usize = 64;
const MAX_FEEDBACK_TAG_VALUE_BYTES: usize = 1024;
const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
const MAX_TOTAL_ATTACHMENT_BYTES: usize = 40 * 1024 * 1024;
/// Maximum extra attachment candidates considered per upload, excluding built-in logs
/// and feedback diagnostics. Failed and oversized candidates still consume attempts.
pub const MAX_FEEDBACK_EXTRA_ATTACHMENT_ATTEMPTS: usize = 64;
const MAX_OMITTED_ATTACHMENT_DETAILS: usize = 16;
const MAX_OMISSION_DETAIL_BYTES: usize = 256;

/// Structured request/auth fields that should be attached to feedback uploads.
pub struct FeedbackRequestTags<'a> {
    pub endpoint: &'a str,
    pub auth_header_attached: bool,
    pub auth_header_name: Option<&'a str>,
    pub auth_mode: Option<&'a str>,
    pub auth_retry_after_unauthorized: Option<bool>,
    pub auth_recovery_mode: Option<&'a str>,
    pub auth_recovery_phase: Option<&'a str>,
    pub auth_connection_reused: Option<bool>,
    pub auth_request_id: Option<&'a str>,
    pub auth_cf_ray: Option<&'a str>,
    pub auth_error: Option<&'a str>,
    pub auth_error_code: Option<&'a str>,
    pub auth_recovery_followup_success: Option<bool>,
    pub auth_recovery_followup_status: Option<u16>,
}

struct FeedbackRequestSnapshot<'a> {
    endpoint: &'a str,
    auth_header_attached: bool,
    auth_header_name: &'a str,
    auth_mode: &'a str,
    auth_retry_after_unauthorized: String,
    auth_recovery_mode: &'a str,
    auth_recovery_phase: &'a str,
    auth_connection_reused: String,
    auth_request_id: &'a str,
    auth_cf_ray: &'a str,
    auth_error: &'a str,
    auth_error_code: &'a str,
    auth_recovery_followup_success: String,
    auth_recovery_followup_status: String,
}

impl<'a> FeedbackRequestSnapshot<'a> {
    fn from_tags(tags: &'a FeedbackRequestTags<'a>) -> Self {
        Self {
            endpoint: bounded_feedback_tag(tags.endpoint),
            auth_header_attached: tags.auth_header_attached,
            auth_header_name: bounded_feedback_tag(tags.auth_header_name.unwrap_or("")),
            auth_mode: bounded_feedback_tag(tags.auth_mode.unwrap_or("")),
            auth_retry_after_unauthorized: tags
                .auth_retry_after_unauthorized
                .map_or_else(String::new, |value| value.to_string()),
            auth_recovery_mode: bounded_feedback_tag(tags.auth_recovery_mode.unwrap_or("")),
            auth_recovery_phase: bounded_feedback_tag(tags.auth_recovery_phase.unwrap_or("")),
            auth_connection_reused: tags
                .auth_connection_reused
                .map_or_else(String::new, |value| value.to_string()),
            auth_request_id: bounded_feedback_tag(tags.auth_request_id.unwrap_or("")),
            auth_cf_ray: bounded_feedback_tag(tags.auth_cf_ray.unwrap_or("")),
            auth_error: bounded_feedback_tag(tags.auth_error.unwrap_or("")),
            auth_error_code: bounded_feedback_tag(tags.auth_error_code.unwrap_or("")),
            auth_recovery_followup_success: tags
                .auth_recovery_followup_success
                .map_or_else(String::new, |value| value.to_string()),
            auth_recovery_followup_status: tags
                .auth_recovery_followup_status
                .map_or_else(String::new, |value| value.to_string()),
        }
    }
}

pub fn emit_feedback_request_tags(tags: &FeedbackRequestTags<'_>) {
    let snapshot = FeedbackRequestSnapshot::from_tags(tags);
    tracing::info!(
        target: FEEDBACK_TAGS_TARGET,
        endpoint = snapshot.endpoint,
        auth_header_attached = snapshot.auth_header_attached,
        auth_header_name = snapshot.auth_header_name,
        auth_mode = snapshot.auth_mode,
        auth_retry_after_unauthorized = &snapshot.auth_retry_after_unauthorized,
        auth_recovery_mode = snapshot.auth_recovery_mode,
        auth_recovery_phase = snapshot.auth_recovery_phase,
        auth_connection_reused = &snapshot.auth_connection_reused,
        auth_request_id = snapshot.auth_request_id,
        auth_cf_ray = snapshot.auth_cf_ray,
        auth_error = snapshot.auth_error,
        auth_error_code = snapshot.auth_error_code,
        auth_recovery_followup_success = &snapshot.auth_recovery_followup_success,
        auth_recovery_followup_status = &snapshot.auth_recovery_followup_status,
    );
}

pub fn emit_feedback_request_tags_with_auth_env(
    tags: &FeedbackRequestTags<'_>,
    auth_env: &AuthEnvTelemetry,
) {
    let snapshot = FeedbackRequestSnapshot::from_tags(tags);
    tracing::info!(
        target: FEEDBACK_TAGS_TARGET,
        endpoint = snapshot.endpoint,
        auth_header_attached = snapshot.auth_header_attached,
        auth_header_name = snapshot.auth_header_name,
        auth_mode = snapshot.auth_mode,
        auth_retry_after_unauthorized = &snapshot.auth_retry_after_unauthorized,
        auth_recovery_mode = snapshot.auth_recovery_mode,
        auth_recovery_phase = snapshot.auth_recovery_phase,
        auth_connection_reused = &snapshot.auth_connection_reused,
        auth_request_id = snapshot.auth_request_id,
        auth_cf_ray = snapshot.auth_cf_ray,
        auth_error = snapshot.auth_error,
        auth_error_code = snapshot.auth_error_code,
        auth_recovery_followup_success = &snapshot.auth_recovery_followup_success,
        auth_recovery_followup_status = &snapshot.auth_recovery_followup_status,
        // Custom provider `env_key` is arbitrary config text, so emit only a safe bucket.
        auth_env_refresh_token_url_override_present = auth_env.refresh_token_url_override_present,
    );
}

#[derive(Clone)]
pub struct CodexFeedback {
    inner: Arc<FeedbackInner>,
}

impl Default for CodexFeedback {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexFeedback {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(FeedbackInner::new(DEFAULT_MAX_BYTES)),
        }
    }

    pub fn make_writer(&self) -> FeedbackMakeWriter {
        FeedbackMakeWriter {
            inner: self.inner.clone(),
        }
    }

    pub fn snapshot(&self, session_id: Option<ThreadId>) -> FeedbackSnapshot {
        self.snapshot_with_logs(session_id, /*include_logs*/ true)
    }

    /// Capture feedback metadata, collecting built-in attachments only when requested.
    pub fn snapshot_with_logs(
        &self,
        session_id: Option<ThreadId>,
        include_logs: bool,
    ) -> FeedbackSnapshot {
        let bytes = if include_logs {
            // Allocate before locking; only the retained byte copy needs the ring.
            let mut bytes = Vec::with_capacity(DEFAULT_MAX_BYTES + TRUNCATION_MARKER_MAX_BYTES);
            #[allow(clippy::expect_used)]
            self.inner
                .ring
                .lock()
                .expect("mutex poisoned")
                .copy_snapshot_to(&mut bytes);
            bytes
        } else {
            Vec::new()
        };
        let tags = {
            #[allow(clippy::expect_used)]
            let guard = self.inner.tags.lock().expect("mutex poisoned");
            guard.clone()
        };
        FeedbackSnapshot {
            bytes,
            tags,
            feedback_diagnostics: if include_logs {
                FeedbackDiagnostics::collect_from_env()
            } else {
                FeedbackDiagnostics::default()
            },
            thread_id: session_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| format!("no-active-thread-{}", ThreadId::new())),
        }
    }
}

struct FeedbackInner {
    ring: Mutex<RingBuffer>,
    tags: Mutex<BTreeMap<String, String>>,
}

impl FeedbackInner {
    fn new(max_bytes: usize) -> Self {
        Self {
            ring: Mutex::new(RingBuffer::new(max_bytes)),
            tags: Mutex::new(BTreeMap::new()),
        }
    }
}

#[derive(Clone)]
pub struct FeedbackMakeWriter {
    inner: Arc<FeedbackInner>,
}

impl<'a> MakeWriter<'a> for FeedbackMakeWriter {
    type Writer = FeedbackWriter;

    fn make_writer(&'a self) -> Self::Writer {
        FeedbackWriter {
            inner: self.inner.clone(),
        }
    }
}

pub struct FeedbackWriter {
    inner: Arc<FeedbackInner>,
}

impl Write for FeedbackWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.ring.lock().map_err(|_| io::ErrorKind::Other)?;
        guard.push_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct RingBuffer {
    max: usize,
    buf: VecDeque<u8>,
    dropped_bytes: usize,
}

impl RingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            max: capacity,
            buf: VecDeque::with_capacity(capacity),
            dropped_bytes: 0,
        }
    }

    fn len(&self) -> usize {
        self.buf.len()
    }

    fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        let dropped = data.len().saturating_sub(self.max - self.len());
        self.dropped_bytes = self.dropped_bytes.saturating_add(dropped);

        // If the incoming chunk is larger than capacity, keep only the trailing bytes.
        if data.len() >= self.max {
            self.buf.clear();
            let start = data.len() - self.max;
            self.buf.extend(data[start..].iter().copied());
            return;
        }

        // Evict from the front if we would exceed capacity.
        let needed = self.len() + data.len();
        if needed > self.max {
            let to_drop = needed - self.max;
            self.buf.drain(..to_drop);
        }

        self.buf.extend(data.iter().copied());
    }

    fn copy_snapshot_to(&self, bytes: &mut Vec<u8>) {
        if self.dropped_bytes != 0 {
            // The marker is outside the ring so it cannot evict useful bytes.
            let _ = writeln!(
                bytes,
                "[codex-feedback: log truncated; {} earlier bytes discarded]",
                self.dropped_bytes
            );
        }
        let (head, tail) = self.buf.as_slices();
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(tail);
    }
}

pub struct FeedbackSnapshot {
    bytes: Vec<u8>,
    tags: BTreeMap<String, String>,
    feedback_diagnostics: FeedbackDiagnostics,
    pub thread_id: String,
}

/// Bounded counts from collection before envelope attachment reads begin.
#[derive(Clone, Copy, Debug, Default)]
pub struct FeedbackCollectionOmissions {
    pub subtree_unavailable: bool,
    pub unselected_threads: usize,
    pub unresolved_rollouts: usize,
}

pub struct FeedbackAttachmentPath {
    pub path: PathBuf,
    /// A selected rollout, rather than an arbitrary user-supplied log. Hydrate
    /// validated sidecars within the upload budget instead of exporting stubs.
    pub hydrate_rollout: bool,
    /// Optional filename to use for the uploaded attachment instead of `path`'s basename.
    pub attachment_filename_override: Option<String>,
}

/// In-memory attachment to include in a feedback upload.
///
/// Use this for generated diagnostics that should not be materialized on disk,
/// such as the redacted doctor report. File-backed artifacts should use
/// `FeedbackAttachmentPath` so upload-time read failures can be logged and
/// skipped independently.
pub struct FeedbackAttachment {
    /// Attachment filename shown in Sentry and in the feedback consent UI.
    pub filename: String,
    /// Optional MIME type for consumers that render or classify attachments.
    pub content_type: Option<String>,
    /// Attachment bytes captured before the upload starts.
    pub buffer: Vec<u8>,
}

struct FeedbackUploadAttachment<'a> {
    buffer: Cow<'a, [u8]>,
    filename: Cow<'a, str>,
    content_type: Option<Cow<'a, str>>,
}

/// Inputs that control one feedback upload to Sentry.
///
/// The caller is responsible for applying any user-consent gate before setting
/// `include_logs` or passing diagnostic attachments. This type only describes
/// what to upload once that decision has been made.
pub struct FeedbackUploadOptions<'a> {
    pub classification: &'a str,
    /// Bounded before being included in the event and its searchable reason tag.
    pub reason: Option<&'a str>,
    /// At most 64 non-reserved entries are examined, in key order. Long keys
    /// are omitted and values are capped at a UTF-8 boundary.
    pub tags: Option<&'a BTreeMap<String, String>>,
    pub include_logs: bool,
    /// Generated attachments that are already buffered and safe to upload.
    ///
    /// These are included after `codex-logs.log` and before path-backed rollout
    /// attachments. They are only passed by the caller after any user consent
    /// gate has decided logs and diagnostics should be uploaded.
    pub extra_attachments: &'a [FeedbackAttachment],
    pub extra_attachment_paths: &'a [FeedbackAttachmentPath],
    pub session_source: Option<SessionSource>,
    pub logs_override: Option<Vec<u8>>,
}

impl FeedbackSnapshot {
    /// Refresh log bytes without changing the captured metadata or thread identity.
    pub fn refresh_logs(&mut self, feedback: &CodexFeedback) {
        self.bytes.clear();
        self.bytes.reserve(DEFAULT_MAX_BYTES + TRUNCATION_MARKER_MAX_BYTES);
        feedback
            .inner
            .ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .copy_snapshot_to(&mut self.bytes);
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn feedback_diagnostics(&self) -> &FeedbackDiagnostics {
        &self.feedback_diagnostics
    }

    pub fn with_feedback_diagnostics(mut self, feedback_diagnostics: FeedbackDiagnostics) -> Self {
        self.feedback_diagnostics = feedback_diagnostics;
        self
    }

    pub fn feedback_diagnostics_attachment_text(&self, include_logs: bool) -> Option<String> {
        if !include_logs {
            return None;
        }

        self.feedback_diagnostics.attachment_text()
    }

    /// Exports a unique snapshot. The caller owns removal of the returned file.
    pub fn save_to_temp_file(&self) -> io::Result<PathBuf> {
        let mut file = tempfile::Builder::new()
            .prefix("codex-feedback-")
            .suffix(".log")
            .tempfile()?;
        file.write_all(self.as_bytes())?;
        file.flush()?;
        let (_, path) = file.keep().map_err(|error| error.error)?;
        Ok(path)
    }

    /// Borrows captured payloads and owns newly read ones, in upload order.
    fn feedback_attachment_payloads<'a>(
        &'a self,
        include_logs: bool,
        extra_attachments: &'a [FeedbackAttachment],
        extra_attachment_paths: &[FeedbackAttachmentPath],
        logs_override: Option<Vec<u8>>,
    ) -> (Vec<FeedbackUploadAttachment<'a>>, AttachmentOmissions) {
        // Buffered attachments already take priority over paths in the byte budget.
        // Keep that order for the shared attempt budget as well.
        let (extra_attachments, unexamined_attachments) = extra_attachments
            .split_at(extra_attachments.len().min(MAX_FEEDBACK_EXTRA_ATTACHMENT_ATTEMPTS));
        let remaining_attempts = MAX_FEEDBACK_EXTRA_ATTACHMENT_ATTEMPTS - extra_attachments.len();
        let (extra_attachment_paths, unexamined_paths) =
            extra_attachment_paths.split_at(extra_attachment_paths.len().min(remaining_attempts));

        let mut attachments = Vec::new();
        let mut omitted = AttachmentOmissions {
            unexamined_candidates: unexamined_attachments.len().saturating_add(unexamined_paths.len()),
            ..Default::default()
        };
        let mut remaining = MAX_TOTAL_ATTACHMENT_BYTES;

        if include_logs {
            let logs = logs_override.as_deref().unwrap_or(&self.bytes);
            if reserve_attachment_bytes("codex-logs.log", logs.len(), &mut remaining, &mut omitted)
            {
                attachments.push(FeedbackUploadAttachment {
                    buffer: logs_override.map_or_else(
                        || Cow::Borrowed(self.bytes.as_slice()),
                        Cow::Owned,
                    ),
                    filename: Cow::Borrowed("codex-logs.log"),
                    content_type: Some(Cow::Borrowed("text/plain")),
                });
            }
        }

        attachments.extend(
            extra_attachments
                .iter()
                .filter(|attachment| {
                    reserve_attachment_bytes(
                        bounded_str(&attachment.filename, MAX_ATTACHMENT_FILENAME_BYTES),
                        attachment.buffer.len(),
                        &mut remaining,
                        &mut omitted,
                    )
                })
                .map(|attachment| FeedbackUploadAttachment {
                    buffer: Cow::Borrowed(attachment.buffer.as_slice()),
                    filename: Cow::Borrowed(bounded_str(
                        &attachment.filename,
                        MAX_ATTACHMENT_FILENAME_BYTES,
                    )),
                    content_type: attachment
                        .content_type
                        .as_deref()
                        .filter(|value| value.len() <= MAX_ATTACHMENT_CONTENT_TYPE_BYTES)
                        .map(Cow::Borrowed),
                }),
        );

        if include_logs && !self.feedback_diagnostics.is_empty() {
            let limit = remaining.min(MAX_ATTACHMENT_BYTES);
            match self.feedback_diagnostics.attachment_text_bounded(limit) {
                Ok(Some(text)) => {
                    remaining -= text.len();
                    attachments.push(FeedbackUploadAttachment {
                        buffer: Cow::Owned(text.into_bytes()),
                        filename: Cow::Borrowed(FEEDBACK_DIAGNOSTICS_ATTACHMENT_FILENAME),
                        content_type: Some(Cow::Borrowed("text/plain")),
                    });
                }
                Ok(None) => {}
                Err(_) => {
                    reserve_attachment_bytes(
                        FEEDBACK_DIAGNOSTICS_ATTACHMENT_FILENAME,
                        limit + 1,
                        &mut remaining,
                        &mut omitted,
                    );
                }
            }
        }

        for attachment_path in extra_attachment_paths {
            let filename = attachment_path
                .attachment_filename_override
                .as_deref()
                .map(Cow::Borrowed)
                .or_else(|| attachment_path.path.file_name().map(|s| s.to_string_lossy()))
                .unwrap_or(Cow::Borrowed("extra-log.log"));
            let filename = if attachment_path.hydrate_rollout {
                filename.strip_suffix(".zst").unwrap_or(&filename)
            } else {
                &filename
            };
            let filename = bounded_str(filename, MAX_ATTACHMENT_FILENAME_BYTES);
            let limit = remaining.min(MAX_ATTACHMENT_BYTES);
            let read = if limit == 0 {
                Ok(None)
            } else if attachment_path.hydrate_rollout {
                codex_rollout::read_rollout_for_feedback(&attachment_path.path, limit).map(Some)
            } else {
                read_file_attachment(&attachment_path.path, limit)
            };
            let data = match read {
                Ok(Some(data)) => data,
                Ok(None) => {
                    reserve_attachment_bytes(filename, limit + 1, &mut remaining, &mut omitted);
                    continue;
                }
                Err(err) => {
                    tracing::warn!(
                        path = %attachment_path.path.display(),
                        error = %err,
                        "failed to read log attachment; skipping"
                    );
                    omitted.record(format_args!("{filename}: read failed: {err}"));
                    continue;
                }
            };
            if !reserve_attachment_bytes(filename, data.len(), &mut remaining, &mut omitted) {
                continue;
            }
            let content_type = match Path::new(filename)
                .extension()
                .and_then(|extension| extension.to_str())
            {
                Some(extension) if extension.eq_ignore_ascii_case("jsonl") => {
                    "text/plain".to_string()
                }
                _ => mime_guess::from_path(filename)
                    .first_or_octet_stream()
                    .essence_str()
                    .to_string(),
            };
            attachments.push(FeedbackUploadAttachment {
                buffer: Cow::Owned(data),
                filename: Cow::Owned(filename.to_owned()),
                content_type: Some(Cow::Owned(content_type)),
            });
        }

        (attachments, omitted)
    }
}

/// Bounds a structured feedback tag before it reaches any tracing formatter.
pub fn bounded_feedback_tag(value: &str) -> &str {
    bounded_str(value, MAX_FEEDBACK_TAG_VALUE_BYTES)
}

#[doc(hidden)]
pub fn bounded_feedback_tag_debug(value: &dyn fmt::Debug) -> impl fmt::Debug + '_ {
    struct TagDebug<'a>(&'a dyn fmt::Debug);

    impl fmt::Debug for TagDebug<'_> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut writer = BoundedTextWriter::with_limit(formatter, MAX_FEEDBACK_TAG_VALUE_BYTES);
            let result = write!(writer, "{:?}", self.0);
            if writer.truncated { Ok(()) } else { result }
        }
    }

    TagDebug(value)
}

fn bounded_str(value: &str, max_bytes: usize) -> &str {
    &value[..value.floor_char_boundary(max_bytes)]
}

fn read_file_attachment(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let (file, metadata) = codex_file_system::open_regular_file_for_read(path)?;
    if metadata.len() > limit as u64 {
        return Ok(None);
    }

    // Check the same handle, then keep the bounded read in case it grows.
    let mut data = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut data)?;
    Ok(Some(data))
}

#[derive(Default)]
struct AttachmentOmissions {
    details: Vec<String>,
    unrecorded_details: usize,
    unexamined_candidates: usize,
}

impl AttachmentOmissions {
    fn record(&mut self, message: fmt::Arguments<'_>) {
        if self.details.len() == MAX_OMITTED_ATTACHMENT_DETAILS {
            self.unrecorded_details += 1;
            return;
        }
        let mut detail = BoundedText::new(MAX_OMISSION_DETAIL_BYTES);
        if detail.write_fmt(message).is_err() {
            const ELLIPSIS: &str = "…";
            let end = detail
                .output
                .floor_char_boundary(MAX_OMISSION_DETAIL_BYTES - ELLIPSIS.len());
            detail.output.truncate(end);
            detail.output.push_str(ELLIPSIS);
        }
        self.details.push(detail.into_string());
    }
}

// Bound formatted text as it is written, before allocating or copying the rest.
struct BoundedTextWriter<W> {
    output: W,
    remaining: usize,
    truncated: bool,
}

type BoundedText = BoundedTextWriter<String>;

impl BoundedText {
    fn new(limit: usize) -> Self {
        Self::with_limit(String::new(), limit)
    }

    fn into_string(self) -> String {
        self.output
    }
}

impl<W> BoundedTextWriter<W> {
    fn with_limit(output: W, remaining: usize) -> Self {
        Self {
            output,
            remaining,
            truncated: false,
        }
    }
}

impl<W: fmt::Write> fmt::Write for BoundedTextWriter<W> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.truncated {
            return Err(fmt::Error);
        }
        let prefix = bounded_str(text, self.remaining);
        self.output.write_str(prefix)?;
        self.remaining -= prefix.len();
        if prefix.len() == text.len() {
            Ok(())
        } else {
            self.truncated = true;
            Err(fmt::Error)
        }
    }
}

fn reserve_attachment_bytes(
    filename: &str,
    bytes: usize,
    remaining: &mut usize,
    omitted: &mut AttachmentOmissions,
) -> bool {
    if bytes > MAX_ATTACHMENT_BYTES || bytes > *remaining {
        tracing::warn!(
            filename,
            bytes,
            "feedback attachment exceeds upload byte budget; skipping"
        );
        // Path-backed reads stop one byte past the limit, so report the limit, not a size.
        if bytes > MAX_ATTACHMENT_BYTES {
            omitted.record(format_args!(
                "{filename}: exceeds the {MAX_ATTACHMENT_BYTES}-byte attachment limit"
            ));
        } else {
            omitted.record(format_args!(
                "{filename}: exceeds the remaining {remaining}-byte upload budget"
            ));
        }
        return false;
    }
    *remaining -= bytes;
    true
}

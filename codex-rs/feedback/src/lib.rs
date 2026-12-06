use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::collections::btree_map::Entry;
use std::fmt;
use std::fmt::Write as _;
use std::io::Read;
use std::io::Write;
use std::io::{self};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_http_client::BlockingHttpClient;
use codex_http_client::BlockingHttpClientBuilder;
use codex_login::AuthEnvTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::protocol::SessionSource;
use sentry::types::Dsn;
use tracing::Event;
use tracing::Level;
use tracing::field::Visit;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::FormattedFields;
use tracing_subscriber::fmt::format::DefaultFields;
use tracing_subscriber::fmt::format::FormatEvent;
use tracing_subscriber::fmt::format::FormatFields;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::registry::LookupSpan;

pub(crate) mod feedback_diagnostics;
mod auth_recovery;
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
const SENTRY_DSN: &str =
    "https://ae32ed50620d7a7792c1ce5df38b3e3e@o33249.ingest.us.sentry.io/4510195390611458";
/// Allowance for connecting and for Sentry to acknowledge the envelope.
const UPLOAD_BASE_TIMEOUT: Duration = Duration::from_secs(10);
/// Conservative sustained upload rate that extends the deadline for large envelopes.
const UPLOAD_MIN_BYTES_PER_SEC: u64 = 256 * 1024;
/// Envelope headers and the event item, beyond the attachment payloads.
const ENVELOPE_OVERHEAD_BYTES: usize = 64 * 1024;
const MAX_ENVELOPE_BYTES: usize = MAX_TOTAL_ATTACHMENT_BYTES + 2 * 1024 * 1024;
const MAX_FEEDBACK_TAG_KEY_BYTES: usize = 128;
const MAX_FEEDBACK_REASON_BYTES: usize = 4096;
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
        auth_env_openai_api_key_present = auth_env.openai_api_key_env_present,
        auth_env_codex_api_key_present = auth_env.codex_api_key_env_present,
        auth_env_codex_api_key_enabled = auth_env.codex_api_key_env_enabled,
        // Custom provider `env_key` is arbitrary config text, so emit only a safe bucket.
        auth_env_provider_key_name = bounded_feedback_tag(auth_env.provider_env_key_name.as_deref().unwrap_or("")),
        auth_env_provider_key_present = auth_env.provider_env_key_present.map_or_else(String::new, |value| value.to_string()),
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

    /// Returns a [`tracing_subscriber`] layer that captures logs in the feedback ring buffer,
    /// bounding formatted records and stored span fields before they reach the ring.
    pub fn logger_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        tracing_subscriber::fmt::layer()
            .with_writer(self.make_writer())
            .event_format(BoundedFeedbackEvent(
                tracing_subscriber::fmt::format()
                    .with_timer(tracing_subscriber::fmt::time::SystemTime)
                    .with_ansi(false)
                    .with_target(false),
            ))
            .fmt_fields(BoundedFeedbackFields(DefaultFields::new()))
            // Capture everything, regardless of the caller's `RUST_LOG`, so feedback includes the
            // full trace when the user uploads a report. OTel export-only targets stay with their
            // exporters, as in the SQLite log sink: accepting them here would keep telemetry
            // builders enabled without an exporter and flood the buffer with per-event records.
            .with_filter(
                Targets::new()
                    .with_default(Level::TRACE)
                    .with_target("codex_http_client::transport", LevelFilter::OFF)
                    .with_target("codex_core::post_sampling_token_estimate", LevelFilter::OFF)
                    .with_target("codex_otel.log_only", LevelFilter::OFF)
                    .with_target("codex_otel.trace_safe", LevelFilter::OFF),
            )
    }

    /// Returns a [`tracing_subscriber`] layer that collects structured metadata for feedback.
    ///
    /// Events with `target: "feedback_tags"` are treated as key/value tags to attach to feedback
    /// uploads later.
    pub fn metadata_layer<S>(&self) -> impl Layer<S> + Send + Sync + 'static
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        FeedbackMetadataLayer {
            inner: self.inner.clone(),
        }
        .with_filter(Targets::new().with_target(FEEDBACK_TAGS_TARGET, Level::TRACE))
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

impl FeedbackUploadAttachment<'_> {
    fn to_writer(&self, mut writer: impl Write) -> io::Result<()> {
        use sentry::protocol::Value;

        // Match Sentry's attachment headers without requiring an owned payload copy.
        writeln!(
            writer,
            r#"{{"type":"attachment","length":{},"filename":{},"attachment_type":"event.attachment","content_type":{}}}"#,
            self.buffer.len(),
            Value::from(self.filename.as_ref()),
            Value::from(
                self.content_type
                    .as_deref()
                    .unwrap_or("application/octet-stream")
            ),
        )?;
        writer.write_all(self.buffer.as_ref())?;
        writeln!(writer)
    }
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

    /// Uploads feedback to Sentry and returns once Sentry has accepted it.
    ///
    /// Prepares attachments synchronously, then sends the envelope with a size-scaled HTTP
    /// timeout. The timeout does not cover local filesystem operations. Async callers must
    /// run this on a blocking thread. An error means acceptance was not confirmed.
    pub fn upload_feedback(&self, options: FeedbackUploadOptions<'_>) -> Result<()> {
        self.upload_feedback_with_unexamined_candidates(options, 0)
    }

    /// Includes the number of extra attachment inputs the caller did not examine because
    /// of its own collection limit. These inputs are not necessarily distinct attachments.
    pub fn upload_feedback_with_unexamined_candidates(
        &self,
        options: FeedbackUploadOptions<'_>,
        unexamined_candidates: usize,
    ) -> Result<()> {
        self.upload_feedback_with_collection_omissions(
            options,
            unexamined_candidates,
            FeedbackCollectionOmissions::default(),
        )
    }

    pub fn upload_feedback_with_collection_omissions(
        &self,
        options: FeedbackUploadOptions<'_>,
        unexamined_candidates: usize,
        collection_omissions: FeedbackCollectionOmissions,
    ) -> Result<()> {
        let dsn: Dsn = SENTRY_DSN
            .parse()
            .map_err(|e| anyhow!("invalid DSN: {e}"))?;
        let client = BlockingHttpClientBuilder::new()
            .build_with_transport_default_proxy()
            .map_err(|err| anyhow!("failed to build feedback upload client: {err}"))?;
        let body = self.encode_envelope(options, unexamined_candidates, collection_omissions)?;
        let deadline = upload_deadline(body.len());
        send_envelope(&client, &dsn, body, deadline)
    }

    fn encode_envelope(
        &self,
        options: FeedbackUploadOptions<'_>,
        unexamined_candidates: usize,
        collection_omissions: FeedbackCollectionOmissions,
    ) -> Result<Vec<u8>> {
        use sentry::protocol::Envelope;
        use sentry::protocol::EnvelopeItem;
        use sentry::protocol::Event;
        use sentry::protocol::Level;
        use sentry::protocol::Value;

        let thread_id = bounded_str(&self.thread_id, MAX_FEEDBACK_TAG_VALUE_BYTES);
        let tags = self.upload_tags(
            thread_id,
            options.classification,
            options.reason,
            options.tags,
            options.session_source.as_ref(),
        );

        let level = match options.classification {
            "bug" | "bad_result" | "safety_check" => Level::Error,
            _ => Level::Info,
        };

        let mut envelope = Envelope::new();
        let title = format!(
            "[{}]: Codex session {}",
            display_classification(options.classification),
            thread_id
        );

        let mut event = Event {
            level,
            message: Some(title.clone()),
            tags,
            ..Default::default()
        };
        if let Some(r) = options.reason {
            use sentry::protocol::Exception;
            use sentry::protocol::Values;

            event.exception = Values::from(vec![Exception {
                ty: title,
                value: Some(bounded_str(r, MAX_FEEDBACK_REASON_BYTES).to_owned()),
                ..Default::default()
            }]);
        }
        let FeedbackCollectionOmissions {
            subtree_unavailable,
            unselected_threads,
            unresolved_rollouts,
        } = collection_omissions;
        if options.include_logs && (subtree_unavailable || unselected_threads != 0 || unresolved_rollouts != 0) {
            event.extra.insert(
                "feedback_collection_omissions".to_string(),
                serde_json::json!({
                    "subtree_unavailable": subtree_unavailable,
                    "unselected_threads": unselected_threads,
                    "unresolved_rollouts": unresolved_rollouts,
                }),
            );
        }
        let (attachments, omitted) = self.feedback_attachment_payloads(
            options.include_logs,
            options.extra_attachments,
            options.extra_attachment_paths,
            options.logs_override,
        );
        // Skips are otherwise only logged locally, after the uploaded logs were captured.
        if !omitted.details.is_empty() {
            event.extra.insert(
                "omitted_attachments".to_string(),
                Value::from(omitted.details),
            );
        }
        if omitted.unrecorded_details != 0 {
            event.extra.insert(
                "omitted_attachment_details_unrecorded".to_string(),
                Value::from(omitted.unrecorded_details as u64),
            );
        }
        let unexamined_candidates =
            unexamined_candidates.saturating_add(omitted.unexamined_candidates);
        if unexamined_candidates != 0 {
            event.extra.insert(
                "unexamined_extra_attachment_candidates".to_string(),
                Value::from(unexamined_candidates as u64),
            );
        }
        envelope.add_item(EnvelopeItem::Event(Box::new(event)));

        let body_capacity = ENVELOPE_OVERHEAD_BYTES
            + attachments
                .iter()
                .map(|attachment| attachment.buffer.len())
                .sum::<usize>();
        let mut body = Vec::with_capacity(body_capacity);
        let mut writer = BoundedEnvelopeWriter(&mut body);
        envelope
            .to_writer(&mut writer)
            .map_err(|err| anyhow!("failed to encode feedback envelope: {err}"))?;
        for attachment in attachments {
            attachment
                .to_writer(&mut writer)
                .map_err(|err| anyhow!("failed to encode feedback envelope: {err}"))?;
        }
        Ok(body)
    }

    fn upload_tags(
        &self,
        thread_id: &str,
        classification: &str,
        reason: Option<&str>,
        client_tags: Option<&BTreeMap<String, String>>,
        session_source: Option<&SessionSource>,
    ) -> BTreeMap<String, String> {
        let cli_version = env!("CARGO_PKG_VERSION");
        let mut tags = BTreeMap::from([
            (String::from("thread_id"), thread_id.to_owned()),
            (
                String::from("classification"),
                bounded_str(classification, MAX_FEEDBACK_TAG_VALUE_BYTES).to_owned(),
            ),
            (String::from("cli_version"), cli_version.to_string()),
        ]);
        if let Some(source) = session_source {
            let mut value = BoundedText::new(MAX_FEEDBACK_TAG_VALUE_BYTES);
            let _ = write!(value, "{source}");
            tags.insert(String::from("session_source"), value.into_string());
        }
        if let Some(r) = reason {
            tags.insert(
                String::from("reason"),
                bounded_str(r, MAX_FEEDBACK_TAG_VALUE_BYTES).to_owned(),
            );
        }

        let reserved = [
            "thread_id",
            "classification",
            "cli_version",
            "session_source",
            "reason",
        ];
        if let Some(client_tags) = client_tags {
            for (key, value) in client_tags
                .iter()
                .filter(|(key, _)| !reserved.contains(&key.as_str()))
                .take(MAX_FEEDBACK_TAGS)
            {
                // Do not truncate keys: two distinct keys could collide.
                if key.len() <= MAX_FEEDBACK_TAG_KEY_BYTES {
                    tags.insert(
                        key.clone(),
                        bounded_str(value, MAX_FEEDBACK_TAG_VALUE_BYTES).to_owned(),
                    );
                }
            }
        }
        for (key, value) in &self.tags {
            if reserved.contains(&key.as_str()) || key.len() > MAX_FEEDBACK_TAG_KEY_BYTES {
                continue;
            }
            if let Entry::Vacant(entry) = tags.entry(key.clone()) {
                entry.insert(value.clone());
            }
        }

        // Apply Sentry's wire limits to every origin after resolving precedence.
        // Omit invalid keys instead of rewriting them and risking collisions.
        tags.retain(|key, value| {
            if key.is_empty()
                || key.len() > 32
                || !key.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-')
                })
            {
                return false;
            }
            let end = value.char_indices().nth(200).map_or(value.len(), |(index, _)| index);
            value.truncate(end);
            if value.contains(['\n', '\r']) {
                *value = value.replace(['\n', '\r'], " ");
            }
            true
        });
        tags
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

struct BoundedEnvelopeWriter<'a>(&'a mut Vec<u8>);

impl Write for BoundedEnvelopeWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_ENVELOPE_BYTES - self.0.len() {
            return Err(io::Error::other(
                "feedback envelope exceeds its encoded byte limit",
            ));
        }
        if bytes.len() > self.0.capacity() - self.0.len()
            && self.0.capacity() > MAX_ENVELOPE_BYTES / 2
        {
            // Avoid doubling a nearly full envelope just to fit its headers.
            self.0.reserve_exact(MAX_ENVELOPE_BYTES - self.0.len());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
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

const FEEDBACK_EVENT_FORMAT_BYTES: usize = 4 * 1024 * 1024;
const FEEDBACK_SPAN_FORMAT_BYTES: usize = 16 * 1024;
const FORMAT_TRUNCATED: &str = " [truncated]";
const FORMAT_INTERRUPTED: &str = " [formatting interrupted]";
// Leave room for either marker without growing past the budget.
const FORMAT_MARKER_BYTES: usize = FORMAT_INTERRUPTED.len();

struct BoundedFeedbackEvent<F>(F);

impl<S, N, F> FormatEvent<S, N> for BoundedFeedbackEvent<F>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut output = BoundedTextWriter::with_limit(
            writer,
            FEEDBACK_EVENT_FORMAT_BYTES - FORMAT_MARKER_BYTES - 1,
        );
        let result = self.0.format_event(ctx, Writer::new(&mut output), event);
        if output.truncated {
            writeln!(output.output, "{FORMAT_TRUNCATED}")
        } else if result.is_err() {
            writeln!(output.output, "{FORMAT_INTERRUPTED}")
        } else {
            Ok(())
        }
    }
}

struct BoundedFeedbackFields(DefaultFields);

impl BoundedFeedbackFields {
    fn write<'a>(
        &self,
        writer: Writer<'a>,
        written: usize,
        fields: impl RecordFields,
    ) -> fmt::Result {
        let Some(available) =
            (FEEDBACK_SPAN_FORMAT_BYTES - FORMAT_MARKER_BYTES).checked_sub(written)
        else {
            return Ok(());
        };
        let mut output = BoundedTextWriter::with_limit(writer, available);
        let result = (|| {
            if written != 0 {
                output.write_char(' ')?;
            }
            self.0.format_fields(Writer::new(&mut output), fields)
        })();
        if output.truncated {
            output.output.write_str(FORMAT_TRUNCATED)
        } else if result.is_err() {
            // Returning a formatting error on a new span makes tracing-subscriber
            // try to format the same fields again through an unbounded fallback.
            output.output.write_str(FORMAT_INTERRUPTED)
        } else {
            Ok(())
        }
    }
}

impl<'a> FormatFields<'a> for BoundedFeedbackFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'a>, fields: R) -> fmt::Result {
        self.write(writer, 0, fields)
    }

    fn add_fields(
        &self,
        current: &'a mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        // A truncated record plus its marker already exceeds the payload budget.
        // Don't interpret identical text in an ordinary field as the marker.
        let written = current.fields.len();
        self.write(current.as_writer(), written, fields)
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

/// Deadline for one envelope POST, scaled so large attachments are not cut off on slow links.
fn upload_deadline(body_bytes: usize) -> Duration {
    UPLOAD_BASE_TIMEOUT + Duration::from_secs(body_bytes as u64 / UPLOAD_MIN_BYTES_PER_SEC)
}

/// Sends an encoded envelope and succeeds only when Sentry accepts it.
///
/// The request timeout bounds the whole exchange, so callers are never held past `deadline`.
fn send_envelope(
    client: &BlockingHttpClient,
    dsn: &Dsn,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<()> {
    let user_agent = sentry::ClientOptions::default().user_agent;
    let auth = dsn.to_auth(Some(&user_agent)).to_string();
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::HeaderName::from_static("x-sentry-auth"),
        http::HeaderValue::from_str(&auth)
            .map_err(|err| anyhow!("invalid feedback upload auth header: {err}"))?,
    );
    let response = client
        .post(dsn.envelope_api_url())
        .headers(headers)
        .body(body)
        .timeout(deadline)
        .send()
        .map_err(|err| {
            if err.is_timeout() {
                anyhow!("feedback upload did not finish within {deadline:?}")
            } else {
                anyhow!("feedback upload failed: {}", error_chain(&err))
            }
        })?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!("feedback upload was rejected with HTTP {status}"));
    }
    Ok(())
}

/// Formats an error with its sources, which carry the connect/TLS/proxy cause.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

fn display_classification(classification: &str) -> String {
    match classification {
        "bug" => "Bug".to_string(),
        "bad_result" => "Bad result".to_string(),
        "good_result" => "Good result".to_string(),
        "safety_check" => "Safety check".to_string(),
        _ => "Other".to_string(),
    }
}

#[derive(Clone)]
struct FeedbackMetadataLayer {
    inner: Arc<FeedbackInner>,
}

impl<S> Layer<S> for FeedbackMetadataLayer
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        // This layer is filtered by `Targets`, but keep the guard anyway in case it is used without
        // the filter.
        if event.metadata().target() != FEEDBACK_TAGS_TARGET {
            return;
        }

        let mut visitor = FeedbackTagsVisitor::default();
        event.record(&mut visitor);
        if visitor.tags.is_empty() {
            return;
        }

        #[allow(clippy::expect_used)]
        let mut guard = self.inner.tags.lock().expect("mutex poisoned");
        for (key, value) in visitor.tags {
            if guard.len() >= MAX_FEEDBACK_TAGS && !guard.contains_key(&key) {
                continue;
            }
            guard.insert(key, value);
        }
    }
}

#[derive(Default)]
struct FeedbackTagsVisitor {
    tags: BTreeMap<String, String>,
}

impl Visit for FeedbackTagsVisitor {
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.tags
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.tags.insert(
            field.name().to_string(),
            bounded_str(value, MAX_FEEDBACK_TAG_VALUE_BYTES).to_owned(),
        );
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        let mut formatted = BoundedText::new(MAX_FEEDBACK_TAG_VALUE_BYTES);
        let _ = write!(formatted, "{value:?}");
        self.tags
            .insert(field.name().to_string(), formatted.into_string());
    }
}


#[cfg(test)]
mod collection_omission_tests {
    use super::*;

    #[test]
    fn collection_omissions_survive_a_memory_log_override_without_an_upload() -> Result<()> {
        let feedback = CodexFeedback::new();
        let snapshot = feedback.snapshot_with_logs(None, true);
        for include_logs in [true, false] {
            let envelope = snapshot.encode_envelope(
                FeedbackUploadOptions {
                    classification: "bug",
                    reason: None,
                    tags: None,
                    include_logs,
                    extra_attachments: &[],
                    extra_attachment_paths: &[],
                    session_source: None,
                    logs_override: Some(b"disposable SQLite log fixture".to_vec()),
                },
                0,
                FeedbackCollectionOmissions {
                    subtree_unavailable: true,
                    unselected_threads: 5,
                    unresolved_rollouts: 2,
                },
            )?;
            let event: serde_json::Value = serde_json::from_slice(
                envelope.split(|&byte| byte == b'\n').nth(2).expect("encoded event"),
            )?;
            let omissions = &event["extra"]["feedback_collection_omissions"];
            if include_logs {
                assert_eq!(
                    omissions,
                    &serde_json::json!({
                        "subtree_unavailable": true,
                        "unselected_threads": 5,
                        "unresolved_rollouts": 2,
                    }),
                );
            } else {
                assert!(omissions.is_null());
            }
        }
        Ok(())
    }
}

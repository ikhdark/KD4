use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt::Write as _;
use std::io;
use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_http_client::BlockingHttpClient;
use codex_http_client::BlockingHttpClientBuilder;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientFactory;
use codex_protocol::protocol::SessionSource;
use sentry::types::Dsn;

use crate::BoundedText;
use crate::FeedbackCollectionOmissions;
use crate::FeedbackSnapshot;
use crate::FeedbackUploadAttachment;
use crate::FeedbackUploadOptions;
use crate::MAX_FEEDBACK_TAGS;
use crate::MAX_FEEDBACK_TAG_VALUE_BYTES;
use crate::MAX_TOTAL_ATTACHMENT_BYTES;
use crate::bounded_str;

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

impl FeedbackSnapshot {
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
            .build(HttpClientFactory::new(), ClientRouteClass::Other)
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

/// Deadline for one envelope POST, scaled so large attachments are not cut off on slow links.
fn upload_deadline(body_bytes: usize) -> Duration {
    UPLOAD_BASE_TIMEOUT + Duration::from_secs(body_bytes as u64 / UPLOAD_MIN_BYTES_PER_SEC)
}

/// Sends an encoded envelope and succeeds only when Sentry accepts it.
///
/// The timeout caps HTTP dispatch and response delivery; synchronous transport
/// initialization can outlast it, in which case the envelope is not sent.
fn send_envelope(
    client: &BlockingHttpClient,
    dsn: &Dsn,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<()> {
    let user_agent = sentry::ClientOptions::default().user_agent;
    let auth = dsn.to_auth(Some(&user_agent)).to_string();
    let mut auth = http::HeaderValue::from_str(&auth)
        .map_err(|err| anyhow!("invalid feedback upload auth header: {err}"))?;
    auth.set_sensitive(true);
    let mut headers = http::HeaderMap::new();
    headers.insert(http::HeaderName::from_static("x-sentry-auth"), auth);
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

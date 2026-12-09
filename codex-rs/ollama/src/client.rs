use futures::StreamExt;
use futures::stream::BoxStream;
use semver::Version;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::BuildHasher;
use std::hash::RandomState;
use std::io;
use std::time::Duration;
use tokio::time::Instant;

use crate::line_buffer::LineBuffer;
use crate::parser::pull_events_from_value;
use crate::pull::CliProgressReporter;
use crate::pull::PullEvent;
use codex_runtime_config::config::Config;
use codex_http_client::HttpClient;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpResponse;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::OLLAMA_OSS_PROVIDER_ID;
use codex_model_provider_info::local::local_endpoint_url;
use codex_model_provider_info::local::ollama_uses_openai_compat;

const OLLAMA_CONNECTION_ERROR: &str = "No running Ollama server detected. Start it with: `ollama serve` (after installing). Install instructions: https://github.com/ollama/ollama?tab=readme-ov-file#ollama";
/// Bounds each metadata request made during setup, so a server that accepts the connection but
/// never answers cannot hang startup. Model pulls stream for as long as the download takes.
const SETUP_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const PULL_HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const PULL_PROGRESS_TIMEOUT: Duration = Duration::from_secs(120);
/// Maximum bytes in a pull progress line, excluding its newline delimiter.
const MAX_PULL_LINE_BYTES: usize = 1024 * 1024;

/// Client for interacting with a local Ollama instance.
pub struct OllamaClient {
    client: HttpClient,
    base_url: String,
    uses_openai_compat: bool,
    setup_timeout: Duration,
}

impl OllamaClient {

    /// Reuse the native health response as the initial listing, without caching later listings.
    pub(crate) async fn try_from_oss_provider_with_models(
        config: &Config,
    ) -> io::Result<(Self, io::Result<Vec<String>>)> {
        Self::try_from_provider_with_models(Self::oss_provider(config)?).await
    }

    fn oss_provider(config: &Config) -> io::Result<&ModelProviderInfo> {
        // Note that we must look up the provider from the Config to ensure that
        // any overrides the user has in their config.toml are taken into
        // account.
        config
            .model_providers
            .get(OLLAMA_OSS_PROVIDER_ID)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Built-in provider {OLLAMA_OSS_PROVIDER_ID} not found",),
                )
            })
    }


    async fn try_from_provider_with_models(
        provider: &ModelProviderInfo,
    ) -> io::Result<(Self, io::Result<Vec<String>>)> {
        let client = Self::from_provider(provider).await?;
        let response = client.probe_server().await?;
        let models = if client.uses_openai_compat {
            // Only the OpenAI-compatible endpoint status is used. Do not
            // materialize the discarded listing.
            drop(response);
            client.fetch_models().await
        } else {
            Self::models_from_response(response).await
        };
        Ok((client, models))
    }

    async fn from_provider(provider: &ModelProviderInfo) -> io::Result<Self> {
        let base_url = provider.base_url.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Ollama provider must have a base_url",
            )
        })?;
        let uses_openai_compat = ollama_uses_openai_compat(base_url)?;
        let client = HttpClientBuilder::new()
            .connect_timeout(Duration::from_secs(5))
            .build_with_transport_default_proxy_async()
            .await
            .map_err(io::Error::other)?;
        let client = Self {
            client,
            base_url: base_url.clone(),
            uses_openai_compat,
            setup_timeout: SETUP_REQUEST_TIMEOUT,
        };
        Ok(client)
    }

    /// Probe whether the server is reachable by hitting the appropriate health endpoint.
    async fn probe_server(&self) -> io::Result<HttpResponse> {
        let url = if self.uses_openai_compat {
            local_endpoint_url(&self.base_url, "/models", /*strip_ollama_v1*/ false)?
        } else {
            local_endpoint_url(&self.base_url, "/api/tags", /*strip_ollama_v1*/ true)?
        };
        let resp = self
            .client
            .get(url)
            .timeout(self.setup_timeout)
            .send()
            .await
            .map_err(|err| {
                tracing::warn!("Failed to connect to Ollama server: {err:?}");
                // A connected but silent server needs a different fix than a missing one.
                if err.is_timeout() && !err.is_connect() {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "Ollama server at {} accepted the connection but did not respond within {}s",
                            self.base_url,
                            self.setup_timeout.as_secs_f32()
                        ),
                    )
                } else {
                    io::Error::other(OLLAMA_CONNECTION_ERROR)
                }
            })?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            tracing::warn!(
                "Failed to probe server at {}: HTTP {}",
                self.base_url,
                resp.status()
            );
            Err(io::Error::other(format!(
                "Ollama answered with HTTP {}. Check the configured endpoint and server error; authentication or route configuration may need attention.",
                resp.status()
            )))
        }
    }

    /// Return the list of model names known to the local Ollama instance.
    ///
    /// A rejected listing is an error rather than an empty list, so callers cannot mistake it
    /// for a server without the model.
    pub async fn fetch_models(&self) -> io::Result<Vec<String>> {
        let tags_url = local_endpoint_url(&self.base_url, "/api/tags", /*strip_ollama_v1*/ true)?;
        let resp = self
            .client
            .get(tags_url)
            .timeout(self.setup_timeout)
            .send()
            .await
            .map_err(io::Error::other)?;
        Self::models_from_response(resp).await
    }

    async fn models_from_response(resp: HttpResponse) -> io::Result<Vec<String>> {
        if !resp.status().is_success() {
            return Err(io::Error::other(format!(
                "failed to list models: HTTP {}",
                resp.status()
            )));
        }
        let bytes = codex_http_client::collect_response_body(
            resp.bytes_stream(),
            codex_model_provider_info::local::MAX_LOCAL_CATALOG_BYTES,
        )
        .await
        .map_err(io::Error::other)?;
        let value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        codex_model_provider_info::local::parse_model_ids(
            codex_model_provider_info::ProviderKind::Ollama,
            &value,
        )
    }

    /// Query the server for its version string, returning `None` when unavailable.
    pub async fn fetch_version(&self) -> io::Result<Option<Version>> {
        let version_url =
            local_endpoint_url(&self.base_url, "/api/version", /*strip_ollama_v1*/ true)?;
        let resp = self
            .client
            .get(version_url)
            .timeout(self.setup_timeout)
            .send()
            .await
            .map_err(io::Error::other)?;
        if !resp.status().is_success() {
            return Ok(None);
        }
        // An unreadable body is as inconclusive as an unparsable version string.
        let val = match resp.json::<JsonValue>().await {
            Ok(val) => val,
            Err(err) => {
                tracing::warn!("Failed to read Ollama version response: {err}");
                return Ok(None);
            }
        };
        let Some(version_str) = val.get("version").and_then(|v| v.as_str()).map(str::trim) else {
            return Ok(None);
        };
        let normalized = version_str.trim_start_matches('v');
        match Version::parse(normalized) {
            Ok(version) => Ok(Some(version)),
            Err(err) => {
                tracing::warn!("Failed to parse Ollama version `{version_str}`: {err}");
                Ok(None)
            }
        }
    }

    /// Start a model pull and emit streaming events. The returned stream ends after
    /// a Success or Error event, or when the server closes the connection.
    /// A pull that continues making useful progress has no total duration limit.
    pub async fn pull_model_stream(
        &self,
        model: &str,
    ) -> io::Result<BoxStream<'static, PullEvent>> {
        let url = local_endpoint_url(&self.base_url, "/api/pull", /*strip_ollama_v1*/ true)?;
        // Bound only the initial request through response headers. A reqwest
        // request timeout would also impose a total duration on the download.
        let request = self
            .client
            .post(url)
            .json(&serde_json::json!({"model": model, "stream": true}));
        let resp = tokio::time::timeout(PULL_HEADER_TIMEOUT, request.send())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "Ollama did not return pull response headers within {}s",
                        PULL_HEADER_TIMEOUT.as_secs()
                    ),
                )
            })?
            .map_err(io::Error::other)?;
        if !resp.status().is_success() {
            return Err(io::Error::other(format!(
                "failed to start pull: HTTP {}",
                resp.status()
            )));
        }

        let mut stream = resp.bytes_stream();
        let mut buf = LineBuffer::default();

        let s = async_stream::stream! {
            let mut finished = false;
            let mut deadline = Instant::now() + PULL_PROGRESS_TIMEOUT;
            let mut progress = PullProgress::default();
            let mut malformed = MalformedPullFrames::default();
            let mut frame_index = 0_u64;
            while !finished {
                // Check the clock even when the socket is always ready: junk,
                // partial lines, and repeated statuses must not defeat the deadline.
                let chunk = if Instant::now() < deadline {
                    tokio::time::timeout_at(deadline, stream.next()).await.ok()
                } else {
                    None
                };
                match chunk {
                    Some(Some(Ok(bytes))) => buf.extend_from_slice(&bytes),
                    Some(Some(Err(err))) => {
                        yield PullEvent::Error(
                            malformed.with_summary(format!("pull response interrupted: {err}"))
                        );
                        return;
                    }
                    Some(None) => {
                        // Terminate a final update sent without a trailing newline.
                        buf.extend_from_slice(b"\n");
                        finished = true;
                    }
                    None => {
                        yield PullEvent::Error(malformed.with_summary(format!(
                            "Ollama pull made no progress for {}s",
                            PULL_PROGRESS_TIMEOUT.as_secs()
                        )));
                        return;
                    }
                }
                loop {
                    let line = buf.take_line();
                    let line_len = match &line {
                        // Complete lines include the delimiter, even when synthesized at EOF.
                        Some(line) => line.len() - 1,
                        None => buf.pending_len(),
                    };
                    if line_len > MAX_PULL_LINE_BYTES {
                        yield PullEvent::Error(malformed.with_summary(format!(
                            "pull response line exceeded {MAX_PULL_LINE_BYTES} bytes"
                        )));
                        return;
                    }
                    let Some(line) = line else { break; };
                    frame_index = frame_index.saturating_add(1);
                    let text = match std::str::from_utf8(&line) {
                        Ok(text) => text.trim(),
                        Err(err) => {
                            malformed.record(frame_index, line_len, format_args!(
                                "invalid UTF-8 at byte {}", err.valid_up_to(),
                            ));
                            continue;
                        }
                    };
                    // NDJSON permits blank lines; tolerate colon-prefixed proxy
                    // heartbeat comments without treating them as progress.
                    if text.is_empty() || text.starts_with(':') {
                        continue;
                    }
                    let value = match serde_json::from_str::<JsonValue>(text) {
                        Ok(value) => value,
                        Err(err) => {
                            malformed.record(frame_index, line_len, format_args!(
                                "invalid JSON ({:?}) at column {}", err.classify(), err.column(),
                            ));
                            continue;
                        }
                    };
                    if let Some(err_msg) = value.get("error").and_then(JsonValue::as_str) {
                        yield PullEvent::Error(malformed.with_summary(err_msg.to_string()));
                        return;
                    }
                    let events = pull_events_from_value(&value);
                    if events.is_empty() {
                        malformed.record(frame_index, line_len, format_args!("no pull event fields"));
                        continue;
                    }
                    if progress.advance(&events) {
                        deadline = Instant::now() + PULL_PROGRESS_TIMEOUT;
                    }
                    let succeeded = events.iter().any(|ev| matches!(ev, PullEvent::Success));
                    if succeeded {
                        malformed.warn_if_suppressed();
                    }
                    for ev in events {
                        // Time spent in the consumer (e.g. writing to stderr)
                        // is not time waiting for progress from the server.
                        let paused_at = Instant::now();
                        yield ev;
                        deadline += paused_at.elapsed();
                    }
                    if succeeded {
                        return;
                    }
                }
            }
            if malformed.count != 0 {
                yield PullEvent::Error(malformed.with_summary(
                    "Pull stream ended unexpectedly without success.".to_owned()
                ));
            }
        };

        Ok(Box::pin(s))
    }

    /// Pull a model while reporting progress to the CLI.
    pub(crate) async fn pull_with_cli_progress(&self, model: &str) -> io::Result<()> {
        let mut reporter = publish_cli_progress(
            CliProgressReporter::new(),
            PullEvent::Status(format!("Pulling model {model}...")),
        )
        .await?;
        let mut stream = self.pull_model_stream(model).await?;
        while let Some(event) = stream.next().await {
            // Preserve the parser's event order and original result. Await each
            // publication before fetching another event so stderr cannot
            // accumulate an unbounded queue on a slow reader.
            if !matches!(event, PullEvent::Error(_)) {
                reporter = publish_cli_progress(reporter, event.clone()).await?;
            }
            match event {
                PullEvent::Success => {
                    return Ok(());
                }
                PullEvent::Error(err) => {
                    // Empirically, ollama returns a 200 OK response even when
                    // the output stream includes an error message. Verify with:
                    //
                    // `curl -i http://localhost:11434/api/pull -d '{ "model": "foobarbaz" }'`
                    //
                    // As such, we have to check the event stream, not the
                    // HTTP response status, to determine whether to return Err.
                    return Err(io::Error::other(format!("Pull failed: {err}")));
                }
                PullEvent::ChunkProgress { .. } | PullEvent::Status(_) => {
                    continue;
                }
            }
        }
        Err(io::Error::other(
            "Pull stream ended unexpectedly without success.",
        ))
    }
}

#[derive(Default)]
struct PullProgress {
    // Keep counters and phase identity, not copies of the server's payload strings.
    keys: RandomState,
    completed_by_digest: HashMap<u64, u64>,
    phases: HashSet<u64>,
}

impl PullProgress {
    fn advance(&mut self, events: &[PullEvent]) -> bool {
        // Per-layer status text can cycle while multiple layers download.
        // Only an increase in a layer's high-water mark is byte progress.
        if let Some(PullEvent::ChunkProgress { digest, completed, .. }) = events
            .iter()
            .find(|event| matches!(event, PullEvent::ChunkProgress { .. }))
        {
            let Some(completed) = completed else {
                return false;
            };
            let previous = self.completed_by_digest.entry(self.keys.hash_one(digest)).or_default();
            if *completed > *previous {
                *previous = *completed;
                return true;
            }
            return false;
        }

        events.iter().any(|event| {
            matches!(event, PullEvent::Status(status)
                if !status.trim().is_empty() && self.phases.insert(self.keys.hash_one(status)))
        })
    }
}

#[derive(Default)]
struct MalformedPullFrames {
    count: u64,
    first: Option<String>,
}

impl MalformedPullFrames {
    const WARNING_LIMIT: u64 = 4;

    fn record(&mut self, index: u64, bytes: usize, reason: std::fmt::Arguments<'_>) {
        self.count = self.count.saturating_add(1);
        if self.count <= Self::WARNING_LIMIT {
            // Deliberately retain only byte counts, positions, and categories,
            // never frame contents or the full serde error.
            let diagnostic = format!("malformed Ollama pull frame {index} ({bytes} bytes): {reason}");
            tracing::warn!("{diagnostic}");
            if self.first.is_none() {
                self.first = Some(diagnostic);
            }
        }
    }

    fn with_summary(&self, message: String) -> String {
        match &self.first {
            Some(first) => format!("{message} ({} malformed frames; first: {first})", self.count),
            None => message,
        }
    }

    fn warn_if_suppressed(&self) {
        if self.count > Self::WARNING_LIMIT {
            tracing::warn!(
                count = self.count - Self::WARNING_LIMIT,
                "Additional malformed Ollama pull frames were ignored"
            );
        }
    }
}

async fn publish_cli_progress(
    mut reporter: CliProgressReporter,
    event: PullEvent,
) -> io::Result<CliProgressReporter> {
    tokio::task::spawn_blocking(move || {
        reporter.on_event(&event)?;
        Ok(reporter)
    })
    .await
    .map_err(io::Error::other)?
}


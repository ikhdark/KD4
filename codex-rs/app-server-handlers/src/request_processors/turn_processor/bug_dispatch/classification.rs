use super::BugClassifierRoute;
use super::LOG_TARGET;
use codex_core::CodexResponsesMetadata;
use codex_core::ModelClient;
use codex_core::Prompt;
use codex_core::ResponseEvent;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_models_manager::manager::SharedModelsManager;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::SessionSource;
use codex_state::BugAttemptReceipt;
use codex_state::BugClaim;
use codex_state::BugClassification;
use codex_state::BugFailureCategory;
use codex_state::BugStore;
use crate::request_processors::Arc;
use crate::request_processors::AuthManager;
use crate::request_processors::CancellationToken;
use crate::request_processors::CodexErr;
use crate::request_processors::Config;
use crate::request_processors::ReasoningEffort;
use crate::request_processors::ReasoningSummary;
use crate::request_processors::ResponseItem;
use crate::request_processors::Result;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use super::TurnRequestProcessor;

const BUG_CLASSIFIER_SCHEMA_VERSION: &str = "bug-classification-v2";
const BUG_CLASSIFIER_PROMPT_VERSION: &str = "bug-classifier-prompt-v3";
const BUG_CLASSIFIER_INSTRUCTIONS: &str = concat!(
    "Classify the supplied bug report. ",
    "Return only the requested JSON object. ",
    "The summary may be abstractive. ",
    "For every other populated field, copy the fact exactly as a quote from the report. ",
    "For a unique quote prefer null for occurrence (1 also identifies the first match). ",
    "If it occurs more than once, specify the 1-based occurrence from left to right, including overlapping occurrences. ",
    "For severity quote only a whole critical, high, medium or low label in original case, alone on a line, after severity:, severity=, severity is or severity level:, or immediately before the word severity. ",
    "Otherwise use null. ",
    "Do not infer facts that are not stated in the report.",
);
const REQUIRED_FIELDS: &[&str] = &[
    "summary",
    "severity",
    "failureMechanism",
    "affectedComponents",
    "statedCause",
    "requiredRepair",
];

impl TurnRequestProcessor {
    pub(super) async fn bug_classifier_context(
        &self,
        route: &BugClassifierRoute,
    ) -> Result<BugClassifierContext, BugClassificationFailure> {
        let config = Arc::clone(&route.config);
        let manager = if Arc::ptr_eq(&route.auth_manager, &self.thread_manager.auth_manager())
            && config.codex_home == self.config.codex_home
        {
            self.thread_manager.get_models_manager()
        } else {
            codex_core::build_models_manager(&config, Arc::clone(&route.auth_manager))
        };
        let model_info = manager
            .get_model_info(
                route.requested_model.as_str(),
                &config.to_models_manager_config(),
                config.http_client_factory(),
            )
            .await
            .map_err(|error| {
                tracing::warn!(target: LOG_TARGET, %error, "could not resolve verified model metadata for bug classification");
                BugClassificationFailure::ProviderContextUnavailable
            })?;
        Ok(BugClassifierContext {
            auth_manager: Arc::clone(&route.auth_manager),
            managed_auth_epoch: route.managed_auth_epoch,
            config,
            requested_model: route.requested_model.clone(),
            model_info,
            models_manager: manager,
            session_source: route.session_source.clone(),
            originator: route.originator.clone(),
            shutdown: self.bug_worker_shutdown.clone(),
        })
    }
}

#[derive(Clone)]
pub(super) struct BugClassifierContext {
    auth_manager: Arc<AuthManager>,
    managed_auth_epoch: u64,
    config: Arc<Config>,
    requested_model: String,
    model_info: ModelInfo,
    models_manager: SharedModelsManager,
    session_source: SessionSource,
    originator: String,
    shutdown: CancellationToken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BugClassifierResult {
    summary: String,
    severity: Option<CitedFact>,
    failure_mechanism: Option<CitedFact>,
    affected_components: Vec<CitedFact>,
    stated_cause: Option<CitedFact>,
    required_repair: Option<CitedFact>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CitedFact {
    quote: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    occurrence: Option<usize>,
}

struct ValidatedBugClassification {
    summary: String,
    severity: Option<String>,
    failure_mechanism: Option<String>,
    affected_components_json: String,
    stated_cause: Option<String>,
    required_repair: Option<String>,
}

const CLASSIFIER_EFFORT: ReasoningEffort = ReasoningEffort::Low;

#[derive(Clone, Copy, Debug)]
pub(super) enum BugClassificationFailure {
    Cancelled,
    DeadlineExceeded,
    InputTooLarge,
    UnsupportedEffort,
    Provider,
    ProviderContextUnavailable,
    MalformedOutput,
    Schema,
    Grounding,
}

impl BugClassificationFailure {
    fn category(self) -> BugFailureCategory {
        match self {
            Self::Cancelled => BugFailureCategory::Cancelled,
            // Keep the persisted coarse category compatible with the existing
            // schema; the immutable attempt receipt records the exact outcome.
            Self::DeadlineExceeded => BugFailureCategory::Provider,
            Self::InputTooLarge => BugFailureCategory::Schema,
            Self::UnsupportedEffort | Self::Provider | Self::ProviderContextUnavailable => BugFailureCategory::Provider,
            Self::MalformedOutput => BugFailureCategory::MalformedOutput,
            Self::Schema => BugFailureCategory::Schema,
            Self::Grounding => BugFailureCategory::Grounding,
        }
    }
}

pub(super) async fn classify_bug_claim(
    store: &BugStore,
    shutdown: &CancellationToken,
    claim: BugClaim,
    load_context: impl std::future::Future<
        Output = Result<BugClassifierContext, BugClassificationFailure>,
    >,
) {
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::from_std(claim.work_deadline);
    let mut receipt = BugAttemptReceipt {
        dispatched: Some(false),
        ..Default::default()
    };
    let result = async {
        // Both initial and retry claims cover context discovery with the same
        // budget as provider work. Setup cancellation is proven pre-dispatch.
        let context = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(BugClassificationFailure::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(BugClassificationFailure::DeadlineExceeded),
            context = load_context => context,
        }?;
        receipt.requested_model = context.requested_model.clone();
        receipt.resolved_model = context.model_info.slug.clone();
        tokio::time::timeout_at(deadline, classify_bug_report(&context, &claim, &mut receipt))
            .await
            .unwrap_or(Err(BugClassificationFailure::DeadlineExceeded))
            .map(|classification| (classification, context))
    }
    .await;
    receipt.duration_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    receipt.outcome = match &result {
        Ok(_) => "classified",
        Err(BugClassificationFailure::Cancelled) => "cancelled",
        Err(BugClassificationFailure::DeadlineExceeded) => "deadline_exceeded",
        Err(BugClassificationFailure::InputTooLarge) => "input_too_large",
        Err(BugClassificationFailure::UnsupportedEffort) => "unsupported_effort",
        Err(BugClassificationFailure::Provider) => "provider_error",
        Err(BugClassificationFailure::ProviderContextUnavailable) => "provider_context_unavailable",
        Err(BugClassificationFailure::MalformedOutput) => "malformed_output",
        Err(BugClassificationFailure::Schema) => "schema_error",
        Err(BugClassificationFailure::Grounding) => "grounding_error",
    }
    .into();
    let normalized = result
        .as_ref()
        .map(|(classification, context)| BugClassification {
            summary: &classification.summary,
            severity: classification.severity.as_deref(),
            failure_mechanism: classification.failure_mechanism.as_deref(),
            affected_components_json: &classification.affected_components_json,
            stated_cause: classification.stated_cause.as_deref(),
            required_repair: classification.required_repair.as_deref(),
            classifier_provider_id: OPENAI_PROVIDER_ID,
            classifier_requested_model: &context.requested_model,
            classifier_resolved_model: Some(context.model_info.slug.as_str()),
            classifier_reasoning_effort: CLASSIFIER_EFFORT.as_str(),
            classifier_schema_version: BUG_CLASSIFIER_SCHEMA_VERSION,
            classifier_prompt_version: BUG_CLASSIFIER_PROMPT_VERSION,
        })
        .map_err(|failure| failure.category());
    settle_bug_attempt(store, &claim, &receipt, shutdown, normalized).await;
}

async fn settle_bug_attempt(
    store: &BugStore,
    claim: &BugClaim,
    receipt: &BugAttemptReceipt,
    shutdown: &CancellationToken,
    result: Result<BugClassification<'_>, BugFailureCategory>,
) {
    // Keep the paid result in this worker while retrying its local writes, never
    // dispatching another provider attempt. Receipt accounting must be durable
    // before any write clears the claim, including after semantic failure.
    if !retry_bug_store_write(claim, shutdown, "attempt receipt", || {
        store.record_attempt_receipt(claim, receipt)
    })
    .await
    {
        return;
    }
    match result {
        Ok(classification) => {
            retry_bug_store_write(claim, shutdown, "classification", || {
                store.commit_classification(claim.id, &claim.claim_token, classification.clone())
            })
            .await;
        }
        Err(category) => {
            retry_bug_store_write(claim, shutdown, "failure release", || {
                store.release_failure(claim.id, &claim.claim_token, category)
            })
            .await;
        }
    }
}

async fn retry_bug_store_write<Fut>(
    claim: &BugClaim,
    shutdown: &CancellationToken,
    phase: &str,
    mut write: impl FnMut() -> Fut,
) -> bool
where
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let mut delays = [100, 500, 2_000].into_iter().map(std::time::Duration::from_millis);
    loop {
        match write().await {
            Ok(true) => return true,
            Ok(false) => {
                tracing::warn!(target: LOG_TARGET, bug_id = claim.id, attempt_id = %claim.attempt_id, phase,
                    "bug classifier write found no matching receipt or writer");
                return false;
            }
            Err(error) => {
                // Always try the initial write, even at shutdown or after a
                // provider deadline. Only retries consume the bounded backoff.
                if let Some(delay) = delays.next()
                    && claim.work_deadline.saturating_duration_since(std::time::Instant::now()) > delay
                {
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => {}
                        _ = tokio::time::sleep(delay) => continue,
                    }
                }
                tracing::warn!(target: LOG_TARGET, bug_id = claim.id, attempt_id = %claim.attempt_id, phase, %error,
                    "could not persist bug classifier outcome");
                return false;
            }
        }
    }
}

async fn classify_bug_report(
    context: &BugClassifierContext,
    claim: &BugClaim,
    receipt: &mut BugAttemptReceipt,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let raw_text = &claim.raw_text;
    if std::time::Instant::now() >= claim.work_deadline {
        return Err(BugClassificationFailure::DeadlineExceeded);
    }
    // Bytes conservatively upper-bound text tokens; reserve at least half of
    // the known context for instructions/schema/output. Never excerpt raw
    // evidence: grounded offsets continue to address the unchanged report.
    let input_budget = context.model_info.resolved_context_window()
        .map(|window| (window / 2).min(context.model_info.effective_context_window().unwrap_or(window)))
        .and_then(|window| usize::try_from(window).ok())
        .unwrap_or(4096).min(128 * 1024);
    if raw_text.len() > input_budget {
        return Err(BugClassificationFailure::InputTooLarge);
    }
    let classifier_thread_id =
        ThreadId::from_string(&claim.attempt_id).map_err(|_| BugClassificationFailure::Provider)?;
    let model_client = ModelClient::new(
        Some(Arc::clone(&context.auth_manager)),
        classifier_thread_id,
        context.session_source.clone(),
        context.originator.clone(),
        context.config.model_verbosity,
        None,
        None,
        context.config.http_client_factory(),
    )
    .with_models_manager(Arc::clone(&context.models_manager))
    .with_expected_managed_auth_epoch(Some(context.managed_auth_epoch));

    let mut prompt = Prompt {
        base_instructions: Arc::from(BUG_CLASSIFIER_INSTRUCTIONS),
        input: vec![ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: raw_text.to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }].into(),
        ..Default::default()
    };
    prompt.set_output_schema(Some(bug_classifier_schema()));

    let telemetry = SessionTelemetry::new(
        classifier_thread_id,
        context.requested_model.as_str(),
        context.model_info.slug.as_str(),
        None,
        None,
        None,
        "bug-classifier".to_string(),
        false,
        "bug-classifier".to_string(),
        context.session_source.clone(),
    );
    let responses_metadata =
        CodexResponsesMetadata::for_bug_classifier(&claim.attempt_id, &claim.thread_id, claim.id);
    let mut session = model_client.new_session();
    if context.shutdown.is_cancelled() {
        return Err(BugClassificationFailure::Cancelled);
    }
    codex_core::validate_request_effort_for_model(&context.model_info, Some(&CLASSIFIER_EFFORT))
        .map_err(|_| BugClassificationFailure::UnsupportedEffort)?;
    // Stream setup may fail after send; absence of a response is not evidence
    // of no dispatch or no provider spend.
    receipt.dispatched = None;
    let mut stream = tokio::select! {
        _ = context.shutdown.cancelled() => return Err(BugClassificationFailure::Cancelled),
        result = session.stream(
            &prompt,
            &context.model_info,
            &telemetry,
            Some(CLASSIFIER_EFFORT),
            ReasoningSummary::None,
            None,
            &responses_metadata,
        ) => result.map_err(|_| BugClassificationFailure::Provider)?,
    };

    consume_bug_classification_stream(&mut stream, &context.shutdown, raw_text, receipt).await
}

async fn consume_bug_classification_stream(
    stream: &mut (impl futures::Stream<Item = Result<ResponseEvent, CodexErr>> + Unpin),
    shutdown: &CancellationToken,
    raw_text: &str,
    receipt: &mut BugAttemptReceipt,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let mut completed = false;
    let mut output_count = 0usize;
    let mut output = None;
    loop {
        let event = tokio::select! {
            _ = shutdown.cancelled() => return Err(BugClassificationFailure::Cancelled),
            event = stream.next() => event,
        };
        let Some(event) = event else {
            break;
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                if let Some(usage) = error.terminal_usage() {
                    receipt.token_usage = usage.clone();
                    receipt.terminal_observed = true;
                    receipt.dispatched = Some(true);
                }
                if let Some(response_id) = error.terminal_response_id() {
                    receipt.response_id = Some(response_id.to_owned());
                    receipt.terminal_observed = true;
                    receipt.dispatched = Some(true);
                }
                return Err(BugClassificationFailure::Provider);
            }
        };
        match event {
            ResponseEvent::Created { .. } => {
                // Provider acknowledgement proves dispatch, not completion.
                receipt.dispatched = Some(true);
            }
            ResponseEvent::OutputItemDone(item) => {
                receipt.dispatched = Some(true);
                if matches!(item, ResponseItem::Reasoning { .. }) {
                    continue;
                }
                output_count += 1;
                if let ResponseItem::Message { role, content, .. } = item
                    && role == "assistant"
                    && let [ContentItem::OutputText { text }] = content.as_slice()
                {
                    output = Some(text.clone());
                }
            }
            ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            } => {
                receipt.response_id = Some(response_id);
                receipt.token_usage = token_usage;
                receipt.dispatched = Some(true);
                receipt.terminal_observed = true;
                completed = true;
                break;
            }
            progress if progress.advances_model_response() => {
                // Fresh streams can report output before a Created event. This
                // establishes dispatch without counting a completed item.
                receipt.dispatched = Some(true);
            }
            _ => {}
        }
    }

    if !completed || output_count != 1 {
        return Err(BugClassificationFailure::MalformedOutput);
    }
    let output = output.ok_or(BugClassificationFailure::MalformedOutput)?;
    parse_bug_classification(&output, raw_text)
}

fn parse_bug_classification(
    output: &str,
    raw_text: &str,
) -> Result<ValidatedBugClassification, BugClassificationFailure> {
    let value: Value =
        serde_json::from_str(output).map_err(|_| BugClassificationFailure::MalformedOutput)?;
    let object = value.as_object().ok_or(BugClassificationFailure::Schema)?;
    if object.len() != REQUIRED_FIELDS.len()
        || REQUIRED_FIELDS.iter().any(|key| !object.contains_key(*key))
    {
        return Err(BugClassificationFailure::Schema);
    }
    let result: BugClassifierResult =
        serde_json::from_value(value).map_err(|_| BugClassificationFailure::Schema)?;
    if result.summary.trim().is_empty() {
        return Err(BugClassificationFailure::Schema);
    }

    let severity = result
        .severity
        .map(|fact| normalize_severity(&fact, raw_text))
        .transpose()?;
    let failure_mechanism = result
        .failure_mechanism
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let affected_components = result
        .affected_components
        .iter()
        .map(|fact| validate_free_text_fact(fact, raw_text))
        .collect::<Result<Vec<_>, _>>()?;
    let stated_cause = result
        .stated_cause
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let required_repair = result
        .required_repair
        .map(|fact| validate_free_text_fact(&fact, raw_text))
        .transpose()?;
    let affected_components_json = serde_json::to_string(&affected_components)
        .map_err(|_| BugClassificationFailure::Schema)?;

    Ok(ValidatedBugClassification {
        summary: result.summary,
        severity,
        failure_mechanism,
        affected_components_json,
        stated_cause,
        required_repair,
    })
}

fn validate_free_text_fact(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<String, BugClassificationFailure> {
    Ok(raw_text[grounded_quote_span(fact, raw_text)?].to_owned())
}

fn normalize_severity(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<String, BugClassificationFailure> {
    let span = grounded_quote_span(fact, raw_text)?;
    let quote = &raw_text[span.clone()];
    let trimmed_start = quote.trim_start();
    let start = span.start + (quote.len() - trimmed_start.len());
    let label = trimmed_start.trim_end();
    let end = start + label.len();
    let normalized = label.to_ascii_lowercase();
    let word_char = |ch: char| ch.is_alphanumeric() || ch == '_';
    if !matches!(normalized.as_str(), "critical" | "high" | "medium" | "low")
        || raw_text[..start].chars().next_back().is_some_and(word_char)
        || raw_text[end..].chars().next().is_some_and(word_char)
    {
        return Err(BugClassificationFailure::Grounding);
    }

    // A standalone label or an explicit severity field/phrase provides
    // evidence. A whole word in ordinary prose ("high latency") does not.
    let before = raw_text[..start].rsplit('\n').next().unwrap_or_default();
    let after = raw_text[end..].split('\n').next().unwrap_or_default();
    let heading_markup = [' ', '\t', '\r', '*', '_', '`', '#', '[', ']'];
    let before = before.trim_end_matches(heading_markup).to_ascii_lowercase();
    let after = after.trim_start_matches(heading_markup).to_ascii_lowercase();
    let field = ["severity:", "severity=", "severity is", "severity level:"]
        .iter()
        .any(|suffix| {
            before.strip_suffix(suffix)
                .is_some_and(|prefix| !prefix.chars().next_back().is_some_and(word_char))
        });
    let field_with_space = before.trim_end_matches([':', '=']).trim_end();
    let field_with_space = field_with_space != before
        && field_with_space.strip_suffix("severity")
            .is_some_and(|prefix| !prefix.chars().next_back().is_some_and(word_char));
    let phrase = after.strip_prefix("severity")
        .is_some_and(|suffix| !suffix.chars().next().is_some_and(word_char));
    let standalone = before.trim_matches(heading_markup).is_empty()
        && after.trim_matches(heading_markup).is_empty();
    if !(field || field_with_space || phrase || standalone) {
        return Err(BugClassificationFailure::Grounding);
    }
    Ok(normalized)
}

fn grounded_quote_span(
    fact: &CitedFact,
    raw_text: &str,
) -> Result<std::ops::Range<usize>, BugClassificationFailure> {
    let quote = fact.quote.as_str();
    let Some(first) = quote.chars().next() else {
        return Err(BugClassificationFailure::Grounding);
    };
    let step = first.len_utf8();
    let first_start = raw_text
        .find(quote)
        .ok_or(BugClassificationFailure::Grounding)?;
    let start = match fact.occurrence {
        Some(0) => return Err(BugClassificationFailure::Grounding),
        Some(1) => first_start,
        Some(occurrence) => overlapping_quote_start(quote, raw_text, occurrence)
            .ok_or(BugClassificationFailure::Grounding)?,
        None if raw_text[first_start + step..].contains(quote) => {
            return Err(BugClassificationFailure::Grounding);
        }
        None => first_start,
    };
    // An exact byte match of a nonempty UTF-8 string starts and ends on scalar boundaries.
    Ok(start..start + quote.len())
}

// Prefix fallback (KMP) counts overlapping occurrences in linear time even
// when a long quote repeats at nearly every byte of the source.
fn overlapping_quote_start(quote: &str, raw_text: &str, mut occurrence: usize) -> Option<usize> {
    let needle = quote.as_bytes();
    let mut prefix = vec![0; needle.len()];
    let advance = |mut matched: usize, byte: u8, prefix: &[usize]| {
        while matched != 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched + usize::from(byte == needle[matched])
    };
    for index in 1..needle.len() {
        prefix[index] = advance(prefix[index - 1], needle[index], &prefix);
    }
    let mut matched = 0;
    for (index, byte) in raw_text.bytes().enumerate() {
        matched = advance(matched, byte, &prefix);
        if matched == needle.len() {
            occurrence -= 1;
            if occurrence == 0 {
                return Some(index + 1 - needle.len());
            }
            matched = prefix[matched - 1];
        }
    }
    None
}

fn bug_classifier_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": REQUIRED_FIELDS,
        "properties": {
            "summary": { "type": "string" },
            "severity": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "failureMechanism": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "affectedComponents": { "type": "array", "items": cited_fact_schema() },
            "statedCause": { "anyOf": [{ "type": "null" }, cited_fact_schema()] },
            "requiredRepair": { "anyOf": [{ "type": "null" }, cited_fact_schema()] }
        }
    })
}

fn cited_fact_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["quote", "occurrence"],
        "properties": {
            "quote": { "type": "string" },
            "occurrence": { "anyOf": [{ "type": "null" }, { "type": "integer", "minimum": 1 }] }
        }
    })
}

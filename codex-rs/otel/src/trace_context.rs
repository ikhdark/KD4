//! Reading and attaching the W3C trace context of a span.

mod tracestate;

use std::env;
use std::sync::OnceLock;

use codex_protocol::protocol::W3cTraceContext;
use opentelemetry::Context;
use opentelemetry::propagation::Extractor;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::TraceContextExt;
use opentelemetry::trace::TraceFlags;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tracing::Span;
use tracing::debug;
use tracing::warn;
use tracing_opentelemetry::OpenTelemetrySpanExt;
pub use tracestate::validate_tracestate_entries;
pub use tracestate::validate_tracestate_member;
pub(crate) use tracestate::set_tracestate_entries;
use tracestate::is_w3c_tracestate;
use tracestate::merge_tracestate_entries;
use tracestate::tracestate_entries;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const TRACEPARENT_ENV_VAR: &str = "TRACEPARENT";
const TRACESTATE_ENV_VAR: &str = "TRACESTATE";
static TRACEPARENT_CONTEXT: OnceLock<Option<Context>> = OnceLock::new();

pub fn current_span_w3c_trace_context() -> Option<W3cTraceContext> {
    span_w3c_trace_context(&Span::current())
}

pub fn span_w3c_trace_context(span: &Span) -> Option<W3cTraceContext> {
    let context = span.context();
    let span = context.span();
    let span_context = span.span_context();
    if !span_context.is_valid() {
        return None;
    }

    // Match the SDK's version-00 encoding and sampled-bit mask. Its combined
    // injector would also serialize the inherited state before we merge it.
    let traceparent = format!(
        "00-{}-{}-{:02x}",
        span_context.trace_id(),
        span_context.span_id(),
        span_context.trace_flags() & TraceFlags::SAMPLED,
    );
    let configured_tracestate_guard = tracestate_entries()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    Some(W3cTraceContext {
        traceparent: Some(traceparent),
        tracestate: merge_tracestate_entries(span_context.trace_state(), &configured_tracestate_guard),
    })
}

/// Injects the W3C trace context for `span` into HTTP headers.
///
/// Existing `traceparent` and `tracestate` values are replaced so callers can
/// safely reuse a request header map while keeping the supplied span as the
/// source of truth.
pub fn inject_span_w3c_trace_headers(span: &Span, headers: &mut http::HeaderMap) -> bool {
    headers.remove("traceparent");
    headers.remove("tracestate");
    let Some(trace) = span_w3c_trace_context(span) else {
        return false;
    };
    match trace.traceparent {
        Some(traceparent) => {
            if let Ok(value) = http::HeaderValue::from_str(&traceparent) {
                headers.insert("traceparent", value);
            }
        }
        None => {
            headers.remove("traceparent");
        }
    }
    match trace.tracestate {
        Some(tracestate) => {
            if let Ok(value) = http::HeaderValue::from_str(&tracestate) {
                headers.insert("tracestate", value);
            }
        }
        None => {
            headers.remove("tracestate");
        }
    }
    true
}

pub fn current_span_trace_id() -> Option<String> {
    let context = Span::current().context();
    let span = context.span();
    let span_context = span.span_context();
    if !span_context.is_valid() {
        return None;
    }

    Some(span_context.trace_id().to_string())
}

pub fn context_from_w3c_trace_context(trace: &W3cTraceContext) -> Option<Context> {
    context_from_trace_headers(trace.traceparent.as_deref(), trace.tracestate.as_deref())
}

pub fn set_parent_from_w3c_trace_context(span: &Span, trace: &W3cTraceContext) -> bool {
    if let Some(context) = context_from_w3c_trace_context(trace) {
        span.set_parent(context).is_ok()
    } else {
        false
    }
}

pub fn set_parent_from_context(span: &Span, context: Context) {
    let _ = span.set_parent(context);
}

pub fn traceparent_context_from_env() -> Option<Context> {
    TRACEPARENT_CONTEXT
        .get_or_init(load_traceparent_context)
        .clone()
}

pub(crate) fn context_from_trace_headers(
    traceparent: Option<&str>,
    tracestate: Option<&str>,
) -> Option<Context> {
    let traceparent = traceparent?.trim_matches([' ', '\t']);
    if !is_w3c_traceparent(traceparent) {
        return None;
    }
    let headers = TraceHeaders {
        traceparent: &traceparent[..55],
        tracestate: tracestate
            .map(|value| {
                value.match_indices(',').nth(31).map_or(value, |(end, _)| &value[..end])
            })
            .filter(|value| is_w3c_tracestate(value)),
    };

    let context = TraceContextPropagator::new().extract_with_context(&Context::new(), &headers);
    if !context.span().span_context().is_valid() {
        return None;
    }
    Some(context)
}

struct TraceHeaders<'a> {
    traceparent: &'a str,
    tracestate: Option<&'a str>,
}

impl Extractor for TraceHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        match key {
            "traceparent" => Some(self.traceparent),
            "tracestate" => self.tracestate,
            _ => None,
        }
    }

    fn keys(&self) -> Vec<&str> {
        if self.tracestate.is_some() {
            vec!["traceparent", "tracestate"]
        } else {
            vec!["traceparent"]
        }
    }
}

fn is_w3c_traceparent(header: &str) -> bool {
    // The SDK checks ID values but its hexadecimal parsers also accept short
    // fields. Enforce the fixed W3C prefix before asking it to extract context.
    let mut fields = header.splitn(5, '-');
    let valid_hex = |field: &str, width: usize| {
        field.len() == width && field.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let Some(version) = fields.next().filter(|field| valid_hex(field, 2) && *field != "ff")
    else {
        return false;
    };
    if ![32, 16, 2]
        .into_iter()
        .all(|width| fields.next().is_some_and(|field| valid_hex(field, width)))
    {
        return false;
    }
    // Version 00 ends after the flags. Later versions may carry extension data.
    match fields.next() {
        None => true,
        Some(_) => version != "00",
    }
}

fn load_traceparent_context() -> Option<Context> {
    let traceparent = env::var(TRACEPARENT_ENV_VAR).ok()?;
    let tracestate = env::var(TRACESTATE_ENV_VAR).ok();

    match context_from_trace_headers(Some(&traceparent), tracestate.as_deref()) {
        Some(context) => {
            debug!("TRACEPARENT detected; continuing trace from parent context");
            Some(context)
        }
        None => {
            warn!("TRACEPARENT is set but invalid; ignoring trace context");
            None
        }
    }
}

//! Validates and merges configured tracestate members.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::RwLock;

use opentelemetry::trace::TraceState;
use tracing::warn;

// Trace context propagation can happen outside the provider object, so configured
// tracestate lives beside the process-global tracer provider.
static TRACESTATE_ENTRIES: OnceLock<RwLock<BTreeMap<String, BTreeMap<String, String>>>> =
    OnceLock::new();

pub(crate) fn set_tracestate_entries(
    entries: BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    validate_tracestate_entries(&entries)?;
    let mut guard = tracestate_entries()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = entries;
    Ok(())
}

pub(super) fn is_w3c_tracestate(header: &str) -> bool {
    let mut seen = BTreeSet::new();
    // Match the extractor's bounded prefix. Check the original member before
    // extraction can normalize a malformed value (for example, "key==value").
    header.split_terminator(',').take(32).all(|member| {
        let member = member.trim_matches([' ', '\t']);
        member.is_empty()
            || member.split_once('=').is_some_and(|(key, value)| {
                is_tracestate_member_key(key)
                    && is_header_safe_tracestate_member_value(value)
                    && seen.insert(key)
            })
    })
}

pub(super) fn tracestate_entries() -> &'static RwLock<BTreeMap<String, BTreeMap<String, String>>> {
    TRACESTATE_ENTRIES.get_or_init(|| RwLock::new(BTreeMap::new()))
}

pub(super) fn merge_tracestate_entries(
    tracestate: &TraceState,
    configured_entries: &BTreeMap<String, BTreeMap<String, String>>,
) -> Option<String> {
    // Merge into a plain list: `TraceState::insert` drops the rightmost member of
    // a full list, so a valid member could lose its slot to an invalid one that
    // the final filter discards.
    let inherited = tracestate.into_iter().map(|(key, value)| (key, Cow::Borrowed(value)));
    if configured_entries.is_empty() {
        return encode_tracestate(inherited);
    }
    let mut members: VecDeque<(&str, Cow<'_, str>)> = inherited.collect();

    // Configured members go in front. Reverse iteration keeps deterministic map
    // order while upserting fields inside configured members.
    for (key, fields) in configured_entries.iter().rev() {
        let existing = members.iter().position(|(member_key, _)| *member_key == key);
        let value =
            merge_tracestate_member_fields(existing.map(|index| members[index].1.as_ref()), fields);
        if !is_tracestate_member_key(key) || !is_header_safe_tracestate_member_value(&value) {
            warn!(target: super::LOG_TARGET, "ignoring invalid configured tracestate member update");
            continue;
        }
        if let Some(index) = existing {
            members.remove(index);
        }
        members.push_front((key, Cow::Owned(value)));
    }

    encode_tracestate(members)
}

fn encode_tracestate<'a>(
    members: impl IntoIterator<Item = (&'a str, Cow<'a, str>)>,
) -> Option<String> {
    // The pinned SDK does not enforce all W3C constraints. Preserve valid
    // members in priority order, dropping rightmost entries beyond the limit.
    let mut seen = BTreeSet::new();
    let mut header = String::new();
    for (key, value) in members
        .into_iter()
        .filter(|(key, value)| {
            is_tracestate_member_key(key)
                && is_header_safe_tracestate_member_value(value)
                && seen.insert(*key)
        })
        .take(32)
    {
        if !header.is_empty() {
            header.push(',');
        }
        header.push_str(key);
        header.push('=');
        header.push_str(&value);
    }
    (!header.is_empty()).then_some(header)
}

/// Validates configured tracestate members before they are propagated in W3C trace context.
pub fn validate_tracestate_entries(
    entries: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), Box<dyn std::error::Error>> {
    if entries.len() > 32 {
        return Err(invalid_tracestate_config(
            "configured tracestate exceeds 32 members".to_string(),
        ));
    }
    let entries = entries
        .iter()
        .map(|(key, fields)| encode_tracestate_member_fields(key, fields))
        .collect::<Result<Vec<_>, _>>()?;
    TraceState::from_key_value(
        entries
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    )
    .map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid configured tracestate: {err}"),
        )
    })?;
    Ok(())
}

/// Validates one configured tracestate member and its encoded field value.
pub fn validate_tracestate_member(
    member_key: &str,
    fields: &BTreeMap<String, String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (key, value) = encode_tracestate_member_fields(member_key, fields)?;
    TraceState::from_key_value([(key.as_str(), value.as_str())]).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid configured tracestate: {err}"),
        )
    })?;
    Ok(())
}

fn encode_tracestate_member_fields(
    member_key: &str,
    fields: &BTreeMap<String, String>,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    if !is_tracestate_member_key(member_key) {
        return Err(invalid_tracestate_config(format!(
            "invalid configured tracestate member key {member_key:?}"
        )));
    }
    // Configured fields are encoded into one opaque tracestate member value.
    // Validate both the field grammar and the final header value so malformed
    // config cannot produce propagated trace context that downstream W3C
    // extractors reject.
    let mut encoded = Vec::with_capacity(fields.len());
    for (field_key, value) in fields {
        if !is_configured_tracestate_field_key(field_key) {
            return Err(invalid_tracestate_config(format!(
                "invalid configured tracestate field key {member_key}.{field_key}"
            )));
        }
        if !is_configured_tracestate_field_value(value) {
            return Err(invalid_tracestate_config(format!(
                "invalid configured tracestate value for {member_key}.{field_key}"
            )));
        }
        encoded.push(format!("{field_key}:{value}"));
    }
    let value = encoded.join(";");
    if !is_header_safe_tracestate_member_value(&value) {
        return Err(invalid_tracestate_config(format!(
            "invalid configured tracestate value for {member_key}"
        )));
    }
    Ok((member_key.to_string(), value))
}

fn is_configured_tracestate_field_key(field_key: &str) -> bool {
    !field_key.is_empty()
        && field_key
            .bytes()
            .all(|byte| matches!(byte, b'!'..=b'~') && !matches!(byte, b':' | b';' | b',' | b'='))
}

fn is_configured_tracestate_field_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| is_tracestate_member_value_byte(byte) && byte != b';')
}

fn is_header_safe_tracestate_member_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(is_tracestate_member_value_byte)
        && value.as_bytes().last().is_some_and(|byte| *byte != b' ')
}

fn is_tracestate_member_key(key: &str) -> bool {
    let valid_part = |part: &str, max_len: usize, allow_digit: bool| {
        !part.is_empty()
            && part.len() <= max_len
            && part
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_lowercase() || (allow_digit && b.is_ascii_digit()))
            && part.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'-' | b'*' | b'/')
            })
    };
    match key.split_once('@') {
        Some((tenant, system)) => valid_part(tenant, 241, true) && valid_part(system, 14, false),
        None => valid_part(key, 256, false),
    }
}

fn is_tracestate_member_value_byte(byte: u8) -> bool {
    matches!(byte, b' '..=b'~') && !matches!(byte, b',' | b'=')
}

fn invalid_tracestate_config(message: String) -> Box<dyn std::error::Error> {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message,
    ))
}

fn merge_tracestate_member_fields(
    existing: Option<&str>,
    configured_fields: &BTreeMap<String, String>,
) -> String {
    // W3C TraceState treats member values as opaque strings. The config models
    // values as semicolon-separated key:value fields so selected fields can be
    // upserted without replacing unrelated fields in the same member.
    let mut fields = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(existing) = existing {
        for field in existing.split(';').filter(|field| !field.is_empty()) {
            if let Some((field_key, _)) = field.split_once(':') {
                if let Some(value) = configured_fields.get(field_key) {
                    if seen.insert(field_key) {
                        fields.push(format!("{field_key}:{value}"));
                    }
                    continue;
                }
                seen.insert(field_key);
            }
            fields.push(field.to_string());
        }
    }

    fields.extend(
        configured_fields
            .iter()
            .filter(|(field_key, _)| !seen.contains(field_key.as_str()))
            .map(|(field_key, value)| format!("{field_key}:{value}")),
    );
    // A configured field can contain a terminal space internally, but
    // the complete member cannot end in one. Preserve the field data.
    if let Some(last_safe) = fields.iter().rposition(|field| !field.ends_with(' ')) {
        fields[last_safe..].rotate_left(1);
    }
    fields.join(";")
}

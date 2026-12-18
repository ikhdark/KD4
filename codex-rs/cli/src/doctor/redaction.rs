//! Redact sensitive diagnostic text for probes and both doctor report formats.

pub(super) fn redact_detail(detail: &str) -> String {
    let sanitized = redact_urls(detail);
    if let Some((label, value)) = sanitized.split_once(": ")
        && secret_field(label)
        && !is_safe_presence_value(value)
    {
        return format!("{}: <redacted>", redact_assignments(label));
    }
    redact_assignments(&sanitized)
}

fn secret_field(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    [
        "api_key",
        "api key",
        "authorization",
        "token",
        "secret",
        "password",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

fn redact_assignments(text: &str) -> String {
    text.split_inclusive(char::is_whitespace)
        .map(|part| {
            let token = part.trim_end();
            let suffix = &part[token.len()..];
            if let Some((name, _)) = token.split_once('=')
                && secret_field(name)
            {
                format!("{name}=<redacted>{suffix}")
            } else {
                part.to_string()
            }
        })
        .collect()
}

fn is_safe_presence_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "false" | "yes" | "no" | "present" | "absent" | "missing" | "not set"
    )
}

fn redact_urls(detail: &str) -> String {
    detail
        .split_inclusive(char::is_whitespace)
        .map(redact_url_token)
        .collect()
}

fn redact_url_token(token: &str) -> String {
    let Some(scheme_end) = token.find("://") else {
        return token.to_string();
    };
    let mut suffix_start = token.len();
    while suffix_start > scheme_end + 3
        && matches!(
            token.as_bytes()[suffix_start - 1],
            b' ' | b'\t' | b'\n' | b'\r' | b'.' | b',' | b';' | b':' | b')' | b']'
        )
    {
        suffix_start -= 1;
    }

    let (body, suffix) = token.split_at(suffix_start);
    let scheme_prefix_end = scheme_end + 3;
    let rest = &body[scheme_prefix_end..];
    let authority_end = rest
        .find(['/', '?', '#'])
        .map(|index| scheme_prefix_end + index)
        .unwrap_or(body.len());
    let authority = &body[scheme_prefix_end..authority_end];
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let path = &body[authority_end..];
    let path = path
        .find(['?', '#'])
        .map(|index| &path[..index])
        .unwrap_or(path);
    let path = redact_url_path(path);
    format!(
        "{}{}{}{}",
        &body[..scheme_prefix_end],
        authority,
        path,
        suffix
    )
}

fn redact_url_path(path: &str) -> String {
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let Some(first_segment) = segments.next() else {
        return path.to_string();
    };
    if segments.next().is_some() {
        format!("/{first_segment}/<redacted>")
    } else {
        path.to_string()
    }
}

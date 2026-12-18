pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// Converts a configured ChatGPT URL into the one internal backend base URL
/// used by all runtime consumers.
pub fn canonicalize_chatgpt_base_url(value: &str) -> String {
    let value = value.trim();
    let Ok(mut url) = url::Url::parse(value) else {
        return value.trim_end_matches('/').to_string();
    };

    let path = url.path().trim_end_matches('/');
    let is_known_chatgpt_alias = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(
            url.host_str(),
            Some("chatgpt.com" | "chat.openai.com" | "chatgpt-staging.com")
        )
        && matches!(path, "" | "/backend-api" | "/codex" | "/backend-api/codex");

    if is_known_chatgpt_alias {
        url.set_path("/backend-api");
    } else {
        let path = path.to_string();
        url.set_path(&path);
    }

    let mut canonical = url.to_string();
    if url.path() == "/" && url.query().is_none() && url.fragment().is_none() {
        canonical.pop();
    }
    canonical
}

/// Validates `openai_base_url` and returns its canonical form. Only a loopback
/// IP address can stand in for the ChatGPT Codex service, so account
/// credentials are never sent to another host.
pub fn validate_openai_base_url(value: &str) -> Result<String, String> {
    let url = url::Url::parse(value.trim())
        .map_err(|err| format!("openai_base_url must be an absolute URL: {err}"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(_)) | None => false,
    };
    if !matches!(url.scheme(), "http" | "https") || !loopback {
        return Err(
            "openai_base_url must be an http or https URL on a loopback IP address (127.0.0.0/8 or [::1])"
                .to_string(),
        );
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "openai_base_url must not contain user information, a query, or a fragment".to_string(),
        );
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

//! Shared discovery-only local backend primitives, independent of core/readiness.
use crate::ProviderKind;
use serde_json::Value;
use std::io;
use url::Url;

fn parse_base_url(base_url: &str) -> io::Result<Url> {
    let url =
        Url::parse(base_url).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local provider base URL must have an HTTP(S) origin",
        ));
    }
    Ok(url)
}

pub fn ollama_uses_openai_compat(base_url: &str) -> io::Result<bool> {
    Ok(parse_base_url(base_url)?
        .path()
        .trim_end_matches('/')
        .ends_with("/v1"))
}

/// Append a local backend endpoint without interpreting the base query as path.
pub fn local_endpoint_url(
    base_url: &str,
    endpoint: &str,
    strip_ollama_v1: bool,
) -> io::Result<String> {
    let mut url = parse_base_url(base_url)?;
    let base_path = url.path().trim_end_matches('/');
    let base_path = if strip_ollama_v1 {
        base_path
            .strip_suffix("/v1")
            .unwrap_or(base_path)
            .trim_end_matches('/')
    } else {
        base_path
    };
    let path = format!("{base_path}/{}", endpoint.trim_start_matches('/'));
    url.set_path(&path);
    url.set_fragment(None);
    Ok(url.into())
}

pub fn model_list_url(kind: ProviderKind, base_url: &str) -> io::Result<String> {
    match kind {
        ProviderKind::Ollama => {
            local_endpoint_url(base_url, "/api/tags", /*strip_ollama_v1*/ true)
        }
        ProviderKind::LmStudio => {
            local_endpoint_url(base_url, "/models", /*strip_ollama_v1*/ false)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a local provider",
        )),
    }
}

pub fn parse_model_ids(kind: ProviderKind, value: &Value) -> io::Result<Vec<String>> {
    let (array, id) = match kind {
        ProviderKind::Ollama => ("models", "name"),
        ProviderKind::LmStudio => ("data", "id"),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a local provider",
            ));
        }
    };
    value
        .get(array)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("No '{array}' array in response"),
            )
        })?
        .iter()
        .map(|model| {
            model
                .get(id)
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "Invalid model id in response")
                })
        })
        .collect()
}

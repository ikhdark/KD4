use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

const OTEL_EXPORTERS: [&str; 3] = ["exporter", "trace_exporter", "metrics_exporter"];
const OTEL_HEADER_PLACEHOLDER: &str = "[REDACTED]";

/// Replaces OTEL exporter header values (for example `Authorization`) in a public
/// config projection; names, endpoints, protocol and TLS fields are kept.
pub(super) fn redact_otel_exporter_headers(otel: &mut JsonValue) {
    for field in OTEL_EXPORTERS {
        let Some(exporter) = otel.get_mut(field).and_then(JsonValue::as_object_mut) else {
            continue;
        };
        for settings in exporter.values_mut() {
            let Some(headers) = settings.get_mut("headers").and_then(JsonValue::as_object_mut)
            else {
                continue;
            };
            for value in headers.values_mut() {
                *value = JsonValue::String(OTEL_HEADER_PLACEHOLDER.to_string());
            }
        }
    }
}

/// A client that writes back a redacted read projection must not replace a
/// stored exporter credential with the placeholder: keep the stored user value.
/// Leave out a header that only another layer supplies, which goes on supplying
/// it, and reject a placeholder that has no stored value to stand for.
pub(super) fn restore_redacted_otel_headers(
    config: &mut TomlValue,
    stored: &TomlValue,
    inherited: &TomlValue,
) -> Result<(), String> {
    let Some(otel) = config.get_mut("otel").and_then(TomlValue::as_table_mut) else {
        return Ok(());
    };
    for field in OTEL_EXPORTERS {
        let Some(exporter) = otel.get_mut(field).and_then(TomlValue::as_table_mut) else {
            continue;
        };
        for (kind, settings) in exporter.iter_mut() {
            let Some(headers) = settings.get_mut("headers").and_then(TomlValue::as_table_mut)
            else {
                continue;
            };
            let mut left_out = Vec::new();
            for (name, value) in headers.iter_mut() {
                if value.as_str() != Some(OTEL_HEADER_PLACEHOLDER) {
                    continue;
                }
                let value_in = |document: &TomlValue| {
                    document
                        .get("otel")
                        .and_then(|otel| otel.get(field))
                        .and_then(|exporter| exporter.get(kind.as_str()))
                        .and_then(|settings| settings.get("headers"))
                        .and_then(|headers| headers.get(name.as_str()))
                        .cloned()
                };
                let Some(stored_value) = value_in(stored) else {
                    if value_in(inherited).is_some() {
                        left_out.push(name.clone());
                        continue;
                    }
                    return Err(format!(
                        "otel.{field}.{kind}.headers.{name} is the redaction placeholder \
                         {OTEL_HEADER_PLACEHOLDER}; send the header value or omit the header"
                    ));
                };
                *value = stored_value;
            }
            for name in left_out {
                headers.remove(&name);
            }
        }
    }
    Ok(())
}

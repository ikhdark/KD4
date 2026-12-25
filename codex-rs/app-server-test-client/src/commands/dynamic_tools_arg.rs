//! Owns the --dynamic-tools argument.

use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use codex_app_server_protocol_types::DynamicToolSpec;
use codex_protocol::dynamic_tools::normalize_dynamic_tool_specs;
use serde_json::Value;

pub(super) fn ensure_dynamic_tools_unused(dynamic_tools: &Option<String>, command: &str) -> Result<()> {
    if dynamic_tools.is_some() {
        bail!(
            "dynamic tools are only supported for v2 thread/start; remove --dynamic-tools for {command} or use send-message-v2"
        );
    }
    Ok(())
}

pub(super) async fn parse_dynamic_tools_arg(dynamic_tools: &Option<String>) -> Result<Option<Vec<DynamicToolSpec>>> {
    let Some(raw_arg) = dynamic_tools.as_deref() else {
        return Ok(None);
    };

    let raw_json = if let Some(path) = raw_arg.strip_prefix('@') {
        tokio::fs::read_to_string(Path::new(path))
            .await
            .with_context(|| format!("read dynamic tools file {path}"))?
    } else {
        raw_arg.to_string()
    };

    let value: Value = serde_json::from_str(&raw_json).context("parse dynamic tools JSON")?;
    let values = match value {
        Value::Array(values) => values,
        Value::Object(_) => vec![value],
        _ => bail!("dynamic tools JSON must be an object or array"),
    };
    let tools = normalize_dynamic_tool_specs(values).context("decode dynamic tools")?;

    Ok(Some(tools))
}

//! Owns the JavaScript identifier of a nested tool.

use codex_protocol::ToolName;

pub fn normalize_code_mode_identifier(tool_key: &str) -> String {
    let mut identifier = String::new();

    for (index, ch) in tool_key.chars().enumerate() {
        let is_valid = if index == 0 {
            ch == '_' || ch == '$' || ch.is_ascii_alphabetic()
        } else {
            ch == '_' || ch == '$' || ch.is_ascii_alphanumeric()
        };

        if is_valid {
            identifier.push(ch);
        } else {
            identifier.push('_');
        }
    }

    if identifier.is_empty() {
        "_".to_string()
    } else {
        identifier
    }
}

/// Canonical nested JavaScript identifier. The catalog can also present a
/// shorter, collision-checked spelling without changing this exact name.
pub fn canonical_code_mode_identifier(tool_name: &ToolName) -> String {
    if tool_name.namespace.as_deref() == Some("web") && tool_name.name == "run" {
        return "web.run".to_string();
    }
    use sha2::Digest;
    let raw = tool_name.namespace.as_deref().map_or_else(
        || tool_name.name.clone(), |namespace| format!("{namespace}__{}", tool_name.name),
    );
    let normalized = normalize_code_mode_identifier(&raw);
    if tool_name.namespace.is_none() && normalized == raw { return raw; }
    #[expect(clippy::expect_used, reason = "ToolName serializes only String and Option<String>; retain canonical identity bytes")]
    let identity = serde_json::to_vec(tool_name).expect("tool identity serializes");
    format!("{normalized}__{}", hex::encode(sha2::Sha256::digest(identity)))
}

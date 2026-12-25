//! Diagnoses duplicate machine-readable definitions in the effective base policy
//! before the first request. Never interprets prose or changes the policy.

#[derive(Default)]
struct PolicyDefinition<'a> {
    body: Option<&'a str>,
    redundant: bool,
    conflicting: bool,
}

#[derive(Default)]
struct PolicyDefinitions<'a>(std::collections::BTreeMap<&'a str, PolicyDefinition<'a>>);

impl<'a> PolicyDefinitions<'a> {
    fn from_text(text: &'a str) -> Self {
        // Inline and fenced examples in an authored override are neither
        // definitions nor duplicates.
        let mut definitions = Self::default();
        let mut open = None;
        let mut fence = None;
        let mut offset = 0;
        for raw in text.split_inclusive('\n') {
            let line_start = offset;
            offset += raw.len();
            let line = raw.trim_end();
            let after_indent = line.trim_start_matches(' ');
            if line.len() - after_indent.len() <= 3
                && let Some(marker @ (b'`' | b'~')) = after_indent.bytes().next()
            {
                let width = after_indent.bytes().take_while(|&byte| byte == marker).count();
                if width >= 3 {
                    match fence {
                        None => fence = Some((marker, width)),
                        Some((opened, minimum))
                            if marker == opened
                                && width >= minimum
                                && after_indent[width..].is_empty() =>
                        {
                            fence = None;
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            if fence.is_some() {
                continue;
            }
            if let Some(id) = line
                .strip_prefix("<!-- policy:")
                .and_then(|line| line.strip_suffix(" -->"))
            {
                definitions.0.entry(id).or_default();
                open = Some((id, offset));
            } else if let Some(id) = line
                .strip_prefix("<!-- /policy:")
                .and_then(|line| line.strip_suffix(" -->"))
            {
                let entry = definitions.0.entry(id).or_default();
                if let Some((opened, body_start)) = open.take()
                    && opened == id
                {
                    let body = text[body_start..line_start].trim();
                    if !body.is_empty() {
                        if let Some(first) = entry.body {
                            entry.redundant |= first == body;
                            entry.conflicting |= first != body;
                        } else {
                            entry.body = Some(body);
                        }
                    }
                }
            }
        }
        definitions
    }
}

/// Diagnose duplicate top-level definitions without changing policy or admission.
pub(super) fn audit_effective_policy(text: &str) {
    if !text.contains("<!-- policy:") {
        return;
    }
    for (id, definition) in PolicyDefinitions::from_text(text).0 {
        if id.is_empty()
            || id.len() > 80
            || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b".:_-".contains(&c))
        {
            continue;
        }
        if definition.redundant {
            tracing::info!(policy_id = id, "instruction preflight: redundant policy id");
        }
        if definition.conflicting {
            tracing::warn!(policy_id = id, "instruction preflight: conflicting policy id");
        }
    }
}

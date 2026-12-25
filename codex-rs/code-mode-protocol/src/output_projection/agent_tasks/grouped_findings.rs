//! Owns evidence de-duplication across grouped findings.

use codex_protocol::ToolName;
use serde_json::Value;

/// Keep the first exact body inline and refer to it from later reports. No
/// report or occurrence is removed, and the native JavaScript result is unchanged.
pub(in crate::output_projection) fn grouped_findings_without_repeated_evidence(tool: &ToolName, raw: &Value) -> Option<Value> {
    let tool_matches = match tool.namespace.as_deref() {
        Some("agents") => {
            matches!(tool.name.as_str(), "group_agent_findings" | "agent_task")
        }
        None => matches!(
            tool.name.as_str(),
            "group_agent_findings" | "agent_task" | "agents__agent_task" | "agents__group_agent_findings"
        ),
        _ => false,
    };
    if !tool_matches
        || raw["acceptance"] != "not_evaluated"
        || raw["discards_reports"] != false
        || !raw["groups"].is_array()
        || !raw["verification_candidates"].is_array()
    {
        return None;
    }
    let reports = raw["reports"].as_array()?;
    let mut first = std::collections::HashMap::new();
    let mut duplicates = Vec::new();
    for (index, report) in reports.iter().enumerate() {
        // Only the durable report shape qualifies. Do not rewrite another
        // operation's output or hide any separately selected source detail.
        if !report["assignment_id"].is_string()
            || !report["attempt_id"].is_string()
            || !report["version"].is_u64()
        {
            return None;
        }
        let evidence = report["result"]["evidence"].as_str()?;
        if evidence.len() < 512 {
            continue;
        }
        match first.entry(evidence) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                if report["result"].get("evidence_same_as").is_some() {
                    return None;
                }
                duplicates.push((index, *entry.get()));
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(index);
            }
        }
    }
    if duplicates.is_empty() {
        return None;
    }
    let mut duplicates = duplicates.into_iter().peekable();
    let projected_reports = reports.iter().enumerate().map(|(index, report)| {
        let Some(&(duplicate, first)) = duplicates.peek() else {
            return Some(report.clone());
        };
        if index != duplicate {
            return Some(report.clone());
        }
        duplicates.next();
        let projected = report.as_object()?.iter().map(|(key, value)| {
            let value = if key == "result" {
                let mut fields: serde_json::Map<_, _> = value.as_object()?.iter()
                    .filter(|(key, _)| key.as_str() != "evidence")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                fields.insert("evidence_same_as".into(),
                    Value::String(format!("/reports/{first}/result/evidence")));
                Value::Object(fields)
            } else {
                value.clone()
            };
            Some((key.clone(), value))
        }).collect::<Option<_>>()?;
        Some(Value::Object(projected))
    }).collect::<Option<Vec<_>>>()?;
    let mut projected_reports = Some(Value::Array(projected_reports));
    let projected = raw.as_object()?.iter().map(|(key, value)| {
        let value = if key == "reports" { projected_reports.take()? } else { value.clone() };
        Some((key.clone(), value))
    }).collect::<Option<_>>()?;
    Some(Value::Object(projected))
}

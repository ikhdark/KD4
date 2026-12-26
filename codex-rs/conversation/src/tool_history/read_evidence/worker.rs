//! Bind worker source references to captured Code Mode file reads, never to live files.

use std::collections::BTreeMap;

use codex_utils_string::is_sha256_hex;
use serde_json::Value;

use super::super::ToolHistoryState;

impl ToolHistoryState {
    /// Resolve (canonical URI, lowercase hash prefix) pairs in order, or
    /// return the first unresolved index. This proves neither coverage nor
    /// freshness. A fork, correction or past turn cannot lend its reads.
    pub fn resolve_worker_read_hashes(
        &self,
        thread_id: &str,
        turn_id: &str,
        environment_id: &str,
        prefixes: &[(String, String)],
    ) -> Result<Vec<String>, usize> {
        let mut captures = prefixes.iter()
            .map(|(uri, _)| (uri.as_str(), BTreeMap::<String, bool>::new()))
            .collect::<BTreeMap<_, _>>();
        // Join both native and carrier IDs, not user-controlled printed
        // output or a candidate from the enclosing script.
        for attempt in self.operation_attempts.values().flat_map(|calls| calls.iter()) {
            if attempt.thread_id != thread_id || attempt.turn_id != turn_id {
                continue;
            }
            let Some(read) = self.code_mode_nested_evidence.get(attempt.model_call_id())
                .and_then(|calls| calls.get(&attempt.call_id))
            else {
                continue;
            };
            let observation = &read.observation;
            if !observation.successful || observation.call_id != attempt.call_id {
                continue;
            }
            let Ok(packet) = serde_json::from_str::<Value>(&read.output) else {
                continue;
            };
            let (Some(uri), Some(hash)) = (
                packet["canonical_uri"].as_str(),
                packet["source_sha256"].as_str(),
            ) else {
                continue;
            };
            let Some(hashes) = captures.get_mut(uri) else {
                continue;
            };
            if packet["environment_id"] != environment_id
                || !packet["git_source"].is_null()
                || !packet["canonical_bytes"].is_u64()
                || !is_sha256_hex(hash)
                || packet["results"].as_array().is_none_or(Vec::is_empty)
                || !observation.source_dependencies.iter().any(|dependency| {
                    !dependency.recursive && dependency.locator_uri.as_deref() == Some(uri)
                })
            {
                continue;
            }
            // For decoded UTF-16 this is the original file digest, not
            // canonical_sha256 (the retained UTF-8 representation).
            // Re-registering the call can invalidate its workspace
            // observation after the nested packet was retained.
            let current = observation.source_dependencies_current
                && self.workspace_evidence.get(&attempt.call_id)
                    .is_none_or(|entry| entry.source_dependencies_current);
            *hashes.entry(hash.to_ascii_lowercase()).or_default() |= current;
        }
        prefixes.iter().enumerate().map(|(index, (uri, prefix))| {
            // A superseded digest still counts for prefix collisions. Do
            // not guess between contradictory uninvalidated observations.
            let mut candidates = captures[uri.as_str()].iter()
                .filter(|(hash, current)| **current || hash.starts_with(prefix.as_str()));
            match (candidates.next(), candidates.next()) {
                (Some((hash, true)), None) if hash.starts_with(prefix.as_str()) => Ok(hash.clone()),
                _ => Err(index),
            }
        }).collect()
    }
}

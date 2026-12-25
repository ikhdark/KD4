//! Keeps search output within its byte budget.

use std::collections::HashMap;
use std::io::Write;

use codex_tools::LoadableToolSpec;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ResponsesApiTool;

use super::MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES;
use super::MAX_TOOL_SEARCH_RESULT_BYTES;
use super::ToolSearchQueryKey;
use super::ToolSearchResult;

pub(super) struct ToolSearchResultBuilder {
    tools: Vec<LoadableToolSpec>,
    namespace_indexes: HashMap<String, usize>,
    // Maintain the exact compact JSON size incrementally; an empty array is two bytes.
    encoded_len: usize,
}

impl ToolSearchResultBuilder {
    pub(super) fn new() -> Self {
        Self {
            tools: Vec::new(),
            namespace_indexes: HashMap::new(),
            encoded_len: 2,
        }
    }

    pub(super) fn try_push(&mut self, candidate: &LoadableToolSpec) -> bool {
        let mut next_len = self.encoded_len;
        if let LoadableToolSpec::Namespace(namespace) = candidate
            && let Some(&index) = self.namespace_indexes.get(&namespace.name)
        {
            let LoadableToolSpec::Namespace(existing) = &mut self.tools[index] else {
                unreachable!("namespace index must point to a namespace");
            };
            let mut has_tools = !existing.tools.is_empty();
            for tool in &namespace.tools {
                let Some(len) = appended_len(next_len, has_tools, tool) else {
                    return false;
                };
                next_len = len;
                has_tools = true;
            }
            // A rejected candidate must leave both the namespace and its byte accounting intact.
            existing.tools.extend(namespace.tools.iter().cloned());
        } else {
            let Some(len) = appended_len(next_len, !self.tools.is_empty(), candidate) else {
                return false;
            };
            next_len = len;
            let index = self.tools.len();
            self.tools.push(candidate.clone());
            if let LoadableToolSpec::Namespace(namespace) = candidate {
                self.namespace_indexes.insert(namespace.name.clone(), index);
            }
        }
        self.encoded_len = next_len;
        true
    }

    pub(super) fn finish(self) -> (Vec<LoadableToolSpec>, usize) {
        (self.tools, self.encoded_len)
    }
}

struct ByteBudgetWriter {
    remaining: usize,
    written: usize,
}

impl ByteBudgetWriter {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            written: 0,
        }
    }
}

impl Write for ByteBudgetWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.len() > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "tool search serialization exceeds its byte budget",
            ));
        }
        self.remaining -= buf.len();
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn appended_len(current: usize, needs_separator: bool, value: &impl serde::Serialize) -> Option<usize> {
    let start = current.checked_add(usize::from(needs_separator))?;
    let mut writer = ByteBudgetWriter::new(MAX_TOOL_SEARCH_RESULT_BYTES.checked_sub(start)?);
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(start + writer.written)
}

pub(super) fn serialize_loadable_tools(tools: &[LoadableToolSpec]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::to_value(tool).unwrap_or_else(|err| {
                serde_json::Value::String(crate::tools::context::ToolSearchOutput::serialization_error(err))
            })
        })
        .collect()
}

pub(super) fn tool_search_cache_entry_fits_budget(
    key: &ToolSearchQueryKey,
    result: &ToolSearchResult,
) -> bool {
    // Both representations are retained. Activation names can exceed the response
    // budget when even a compact exact match is too large to return.
    let Some(remaining) = result
        .encoded_tools_len
        .checked_mul(2)
        .and_then(|bytes| bytes.checked_add(key.query.len()))
        .and_then(|bytes| MAX_TOOL_SEARCH_CACHE_ENTRY_BYTES.checked_sub(bytes))
    else {
        return false;
    };
    let mut writer = ByteBudgetWriter::new(remaining);
    if serde_json::to_writer(&mut writer, &result.activation_tools).is_err()
        || serde_json::to_writer(&mut writer, &result.supplemental_tools).is_err()
        || serde_json::to_writer(&mut writer, &result.unactivated_matches).is_err()
        || serde_json::to_writer(&mut writer, &result.unmatched_identifiers).is_err()
    {
        return false;
    }

    // Output schemas are owned by the typed tools but skipped by their serializer.
    let mut schema_fits = |tool: &ResponsesApiTool| {
        serde_json::to_writer(
            &mut writer,
            &tool
                .output_schema
                .as_ref()
                .map(codex_tools::ToolOutputSchema::to_value),
        )
        .is_ok()
    };
    result.tools.iter().all(|tool| match tool {
        LoadableToolSpec::Function(tool) => schema_fits(tool),
        LoadableToolSpec::Namespace(namespace) => namespace.tools.iter().all(|tool| {
            let ResponsesApiNamespaceTool::Function(tool) = tool;
            schema_fits(tool)
        }),
    })
}

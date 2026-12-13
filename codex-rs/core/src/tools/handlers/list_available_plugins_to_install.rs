use std::collections::BTreeMap;
use std::io::Write;

use codex_tools::JsonToolOutput;
use codex_tools::LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME;
use codex_tools::RequestPluginInstallEntry;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::list_available_plugins_to_install_spec::create_list_available_plugins_to_install_tool;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const MAX_DESCRIPTION_CHARS: usize = 240;
const MAX_PREVIEW_ENTRIES: usize = 32;
const MAX_PREVIEW_BYTES: usize = 16 * 1024;
const TRUNCATION_MARKER: &str = "...";

pub struct ListAvailablePluginsToInstallHandler {
    tools: Vec<RequestPluginInstallEntry>,
    on_demand: bool,
}

impl ListAvailablePluginsToInstallHandler {
    pub(crate) fn new(mut tools: Vec<RequestPluginInstallEntry>) -> Self {
        tools.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.id.cmp(&right.id))
        });
        Self {
            tools,
            on_demand: false,
        }
    }

    pub(crate) fn on_demand() -> Self {
        Self {
            tools: Vec::new(),
            on_demand: true,
        }
    }

    fn output(&self) -> Result<JsonToolOutput, FunctionCallError> {
        // Serialize the sorted catalog once without cloning its owned entries.
        // The model preview must never replace the canonical catalog.
        let tools = serde_json::to_value(&self.tools).map_err(|err| {
            FunctionCallError::Fatal(format!(
                "failed to serialize {LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME} response: {err}"
            ))
        })?;
        let preview = tools.as_array().and_then(|tools| catalog_preview(tools));
        let output = JsonToolOutput::new(Value::Object(
            [("tools".into(), tools)].into_iter().collect(),
        ));
        Ok(match preview {
            Some(preview) => output.with_recoverable_model_value(preview),
            None => output,
        })
    }
}

impl ToolExecutor<ToolInvocation> for ListAvailablePluginsToInstallHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        create_list_available_plugins_to_install_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        !self.on_demand
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl ListAvailablePluginsToInstallHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation { payload, .. } = invocation;
        match payload {
            ToolPayload::Function { .. } => {}
            _ => {
                return Err(FunctionCallError::Fatal(format!(
                    "{LIST_AVAILABLE_PLUGINS_TO_INSTALL_TOOL_NAME} handler received unsupported payload"
                )));
            }
        }

        if self.on_demand {
            let tools = super::request_plugin_install::discover_plugin_install_candidates(
                invocation.session.as_ref(),
                invocation.step_context.as_ref(),
            )
            .await?;
            return Ok(boxed_tool_output(
                Self::new(codex_tools::collect_request_plugin_install_entries(&tools)).output()?,
            ));
        }
        Ok(boxed_tool_output(self.output()?))
    }
}

impl CoreToolRuntime for ListAvailablePluginsToInstallHandler {}

// Return no override when the complete catalog already fits unchanged.
fn catalog_preview(tools: &[Value]) -> Option<Value> {
    let metadata = |omitted, descriptions_shortened| {
        json!({
            "total": tools.len(),
            "omitted": omitted,
            "descriptions_shortened": descriptions_shortened,
            "recovery": "Use read_tool_output on the retained output with a root JSON pointer (empty string) or bounded byte ranges; follow continuations for the complete catalog."
        })
    };
    // Reserve the enclosing JSON and the largest possible metadata first.
    let envelope_bytes = json!({
        "tools": [],
        "catalog_preview": metadata(tools.len(), tools.len())
    })
    .to_string()
    .len();
    let mut remaining = MAX_PREVIEW_BYTES - envelope_bytes;
    let mut preview = Vec::new();
    let mut descriptions_shortened = 0;
    for tool in tools.iter().take(MAX_PREVIEW_ENTRIES) {
        let fields = tool.as_object()?;
        let description = fields
            .get("description")
            .and_then(|value| value.as_str())
            .and_then(shortened_description);
        let mut candidate: BTreeMap<&str, &Value> =
            fields.iter().map(|(k, v)| (k.as_str(), v)).collect();
        if let Some(description) = &description {
            candidate.insert("description", description);
        }
        // Measure escaped JSON through a bounded counter before cloning a
        // row; even a single enormous field cannot inflate the preview.
        let separator = usize::from(!preview.is_empty());
        let mut budget = PreviewBudget(remaining.saturating_sub(separator));
        if serde_json::to_writer(&mut budget, &candidate).is_err() {
            break;
        }
        remaining = budget.0;
        descriptions_shortened += usize::from(description.is_some());
        preview.push((fields, description));
    }

    let omitted = tools.len() - preview.len();
    (omitted != 0 || descriptions_shortened != 0).then(|| {
        let shown = preview
            .into_iter()
            .map(|(fields, description)| {
                Value::Object(
                    fields
                        .iter()
                        .map(|(key, value)| {
                            let value = if key == "description" {
                                description.as_ref().unwrap_or(value)
                            } else {
                                value
                            };
                            (key.clone(), value.clone())
                        })
                        .collect(),
                )
            })
            .collect();
        Value::Object(
            [
                ("tools".into(), Value::Array(shown)),
                (
                    "catalog_preview".into(),
                    metadata(omitted, descriptions_shortened),
                ),
            ]
            .into_iter()
            .collect(),
        )
    })
}

fn shortened_description(description: &str) -> Option<Value> {
    let (end, _) = description
        .char_indices()
        .nth(MAX_DESCRIPTION_CHARS - TRUNCATION_MARKER.len())?;
    description[end..].chars().nth(TRUNCATION_MARKER.len())?;
    Some(format!("{}{TRUNCATION_MARKER}", &description[..end]).into())
}

struct PreviewBudget(usize);

impl Write for PreviewBudget {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or(std::io::ErrorKind::FileTooLarge)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}


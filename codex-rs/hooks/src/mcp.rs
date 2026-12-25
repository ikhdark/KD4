use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{Map, Value};
use serde_json::value::RawValue;
use tokio::time::Instant as TokioInstant;

use crate::engine::ConfiguredHandler;
use crate::engine::HookExecution;
use crate::engine::command_runner::CommandOutputFailure;
use crate::engine::command_runner::CommandRunResult;

const TRUST_CHECK_TIMED_OUT: &str = "hook trust verification timed out";

const MAX_INPUT_BYTES: usize = 1024 * 1024;
const EXPANDED_JSON_LIMIT_MESSAGE: &str = "MCP hook input exceeds the 1 MiB expanded JSON limit";
// Bound inspected substitutions, not unrelated event fields. JSON may
// spell even a one-byte character as a six-byte Unicode escape.
const MAX_REFERENCED_FIELD_BYTES: usize = 6 * MAX_INPUT_BYTES;
const MAX_CACHED_EVENT_FIELDS: usize = 64;
const MAX_INPUT_NODES: usize = 64 * 1024;
const MAX_INPUT_DEPTH: usize = 128;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpHookTarget {
    pub server: String,
    pub tool: String,
    pub input: Map<String, Value>,
}

impl McpHookTarget {
    pub(crate) fn references_event_field(&self, field: &str) -> bool {
        fn references(value: &Value, field: &str) -> bool {
            match value {
                Value::Object(values) => values.values().any(|value| references(value, field)),
                Value::Array(values) => values.iter().any(|value| references(value, field)),
                Value::String(text) => placeholder_pattern().captures_iter(text).any(|capture| {
                    capture.name("escape").is_none()
                        && capture["path"].split('.').next() == Some(field)
                }),
                _ => false,
            }
        }
        self.input.values().any(|value| references(value, field))
    }
}

pub struct HookMcpCall {
    pub workspace_access: Option<tokio::sync::watch::Receiver<codex_config::types::WorkspacePluginPolicy>>,
    pub server: String,
    pub tool: String,
    pub input: Map<String, Value>,
    /// Absolute wall-clock limit, shared by input preparation, plugin trust and the call.
    pub wall_deadline: TokioInstant,
    /// Maximum UTF-8 bytes of text accepted from this hook, including separators.
    pub max_output_bytes: usize,
}

impl HookMcpCall {
    /// Report text that would exceed the hook acceptance limit while collecting it.
    pub fn output_limit_error(max_output_bytes: usize) -> anyhow::Error {
        McpHookOutputLimit(max_output_bytes).into()
    }
}

#[derive(Debug)]
struct McpHookOutputLimit(usize);

impl fmt::Display for McpHookOutputLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MCP hook output exceeds its {}-byte text acceptance limit",
            self.0
        )
    }
}

impl std::error::Error for McpHookOutputLimit {}

/// Host adapter into the already-authorized, session-scoped MCP runtime.
/// Enforce the wall deadline while owning the call, and the text acceptance
/// limit before accumulating hook output. The underlying MCP transport may
/// already have materialized its response before the adapter receives it.
pub trait HookMcpExecutor: Send + Sync {
    fn execute(&self, call: HookMcpCall) -> BoxFuture<'_, Result<String>>;
}

pub(crate) async fn run_mcp_tool(
    executor: Option<&dyn HookMcpExecutor>,
    handler: &ConfiguredHandler,
    target: &McpHookTarget,
    event: &SharedMcpEvent<'_>,
    execution: &HookExecution,
) -> CommandRunResult {
    let started = Instant::now();
    // Let Tokio choose the representable cutoff for large configured timeouts.
    let wall_deadline = tokio::time::sleep(Duration::from_secs(handler.timeout_sec)).deadline();
    let started_at = chrono::Utc::now().timestamp();
    let result = async {
        let executor = executor.context("MCP hook executor is unavailable")?;
        let mut budget = InputBudget::new(wall_deadline, MAX_INPUT_BYTES);
        let input = budget.expand_object(&target.input, event, 0)?;
        budget.check_deadline()?;
        if let Some(trust) = &handler.plugin_trust {
            tokio::time::timeout_at(wall_deadline, trust.verify())
                .await
                .context(TRUST_CHECK_TIMED_OUT)??;
            if TokioInstant::now() >= wall_deadline {
                bail!(TRUST_CHECK_TIMED_OUT);
            }
        }
        let call = HookMcpCall {
            workspace_access: handler.workspace_access.clone(),
            server: target.server.clone(),
            tool: target.tool.clone(),
            input,
            wall_deadline,
            max_output_bytes: MAX_OUTPUT_BYTES,
        };
        ensure!(
            TokioInstant::now() < wall_deadline,
            "MCP hook timed out before dispatch"
        );
        ensure!(handler.admitted(), crate::engine::PLUGIN_HOOK_DISABLED);
        // This shares the existing effects ledger; timing out is not rollback.
        if handler.can_change_workspace() {
            execution.mark_effects_possible();
        } else {
            execution.mark_entered();
        }
        let text = executor.execute(call).await?;
        if text.len() > MAX_OUTPUT_BYTES {
            return Err(HookMcpCall::output_limit_error(MAX_OUTPUT_BYTES));
        }
        Ok(text)
    }
    .await;
    let (exit_code, stdout, error, output_failure) = match result {
        Ok(text) => (Some(0), text, None, None),
        Err(error) => (
            None,
            String::new(),
            Some(error.to_string()),
            error
                .is::<McpHookOutputLimit>()
                .then_some(CommandOutputFailure::OutputLimit),
        ),
    };
    CommandRunResult {
        started_at, completed_at: chrono::Utc::now().timestamp(),
        duration_ms: started.elapsed().as_millis().try_into().unwrap_or(i64::MAX),
        exit_code, stdout, stderr: String::new(), error, output_failure,
    }
}

pub(crate) struct SharedMcpEvent<'a> {
    json: &'a str,
    fields: OnceLock<Result<HashMap<String, &'a RawValue>, serde_json::Error>>,
    resolved: Mutex<(usize, HashMap<String, Arc<Value>>)>,
}

impl<'a> SharedMcpEvent<'a> {
    pub(crate) fn new(json: &'a str) -> Self {
        Self {
            json,
            fields: OnceLock::new(),
            resolved: Mutex::default(),
        }
    }

    fn resolve(&self, path: &str, budget: &InputBudget) -> Result<Arc<Value>> {
        let mut resolved = self.resolved.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = resolved.1.get(path) {
            return Ok(Arc::clone(value));
        }

        // Borrow raw field slices; large arrays/strings in unrelated fields
        // are skipped by the parser and never turned into owned Value trees.
        let fields = match self.fields.get_or_init(|| serde_json::from_str(self.json)) {
            Ok(fields) => fields,
            Err(error) => bail!("could not parse MCP hook event: {error}"),
        };
        let missing = || format!("hook input placeholder `${{{path}}}` was not found");
        let mut components = path.split('.');
        let mut raw = fields.get(components.next().unwrap_or_default()).copied().with_context(missing)?;
        for field in components {
            budget.check_deadline()?;
            if !raw.get().starts_with('{') {
                bail!("{}", missing());
            }
            let children: HashMap<String, &RawValue> = serde_json::from_str(raw.get())?;
            raw = children.get(field).copied().with_context(missing)?;
        }
        let bytes = raw.get().len();
        ensure!(
            bytes <= MAX_REFERENCED_FIELD_BYTES,
            EXPANDED_JSON_LIMIT_MESSAGE
        );
        budget.check_deadline()?;
        let value = Arc::new(serde_json::from_str(raw.get())?);
        budget.check_deadline()?;
        if resolved.1.len() < MAX_CACHED_EVENT_FIELDS && bytes <= MAX_INPUT_BYTES - resolved.0 {
            resolved.0 += bytes;
            resolved.1.insert(path.to_owned(), Arc::clone(&value));
        }
        Ok(value)
    }
}

struct InputBudget {
    deadline: TokioInstant,
    bytes_left: usize,
    nodes_left: usize,
    template_bytes_left: usize,
}

impl InputBudget {
    fn new(deadline: TokioInstant, bytes: usize) -> Self {
        Self {
            deadline,
            bytes_left: bytes,
            nodes_left: MAX_INPUT_NODES,
            template_bytes_left: MAX_INPUT_BYTES,
        }
    }

    fn check_deadline(&self) -> Result<()> {
        ensure!(
            TokioInstant::now() < self.deadline,
            "MCP hook input preparation timed out"
        );
        Ok(())
    }

    fn charge_node(&mut self, depth: usize) -> Result<()> {
        self.check_deadline()?;
        ensure!(
            depth <= MAX_INPUT_DEPTH && self.nodes_left > 0,
            "MCP hook input exceeds the nesting or value-count limit"
        );
        self.nodes_left -= 1;
        Ok(())
    }

    fn charge_bytes(&mut self, bytes: usize) -> Result<()> {
        self.bytes_left = self
            .bytes_left
            .checked_sub(bytes)
            .context(EXPANDED_JSON_LIMIT_MESSAGE)?;
        Ok(())
    }

    fn charge_string(&mut self, text: &str) -> Result<()> {
        // Check unescaped length before scanning; a single referenced field can
        // be much larger than the entire budget. Count default JSON escaping.
        self.charge_bytes(text.len().saturating_add(2))?;
        let escape_bytes: usize = text
            .bytes()
            .map(|byte| match byte {
                b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 1,
                0..=0x1f => 5,
                _ => 0,
            })
            .sum();
        self.charge_bytes(escape_bytes)?;
        self.check_deadline()
    }

    fn charge_key(&mut self, key: &str) -> Result<()> {
        self.charge_bytes(1)?; // colon
        self.charge_string(key)
    }

    fn charge_container(&mut self, len: usize) -> Result<()> {
        ensure!(
            len <= self.nodes_left,
            "MCP hook input exceeds the value-count limit"
        );
        self.charge_bytes(2 + len.saturating_sub(1)) // brackets/braces and commas
    }

    fn charge_scalar(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Null | Value::Bool(true) => self.charge_bytes(4),
            Value::Bool(false) => self.charge_bytes(5),
            Value::Number(number) => self.charge_bytes(number.as_str().len()),
            Value::String(text) => self.charge_string(text),
            Value::Array(_) | Value::Object(_) => unreachable!("expected a JSON scalar"),
        }
    }

    // Measure substitutions in place before cloning or serializing them.
    fn charge_value(&mut self, value: &Value, depth: usize) -> Result<()> {
        self.charge_node(depth)?;
        match value {
            Value::Object(object) => {
                self.charge_container(object.len())?;
                for (key, value) in object {
                    self.charge_key(key)?;
                    self.charge_value(value, depth + 1)?;
                }
                Ok(())
            }
            Value::Array(items) => {
                self.charge_container(items.len())?;
                for value in items {
                    self.charge_value(value, depth + 1)?;
                }
                Ok(())
            }
            _ => self.charge_scalar(value),
        }
    }

    fn expand_object(
        &mut self,
        input: &Map<String, Value>,
        event: &SharedMcpEvent<'_>,
        depth: usize,
    ) -> Result<Map<String, Value>> {
        self.charge_node(depth)?;
        self.charge_container(input.len())?;
        let mut expanded = Map::new();
        for (key, value) in input {
            self.charge_key(key)?;
            let value = self.expand_value(value, event, depth + 1)?;
            expanded.insert(key.clone(), value);
        }
        Ok(expanded)
    }

    fn expand_value(
        &mut self,
        value: &Value,
        event: &SharedMcpEvent<'_>,
        depth: usize,
    ) -> Result<Value> {
        match value {
            Value::Object(object) => self.expand_object(object, event, depth).map(Value::Object),
            Value::Array(items) => {
                self.charge_node(depth)?;
                self.charge_container(items.len())?;
                // Do not reserve from a template's unvalidated element count.
                let mut expanded = Vec::new();
                for item in items {
                    expanded.push(self.expand_value(item, event, depth + 1)?);
                }
                Ok(Value::Array(expanded))
            }
            Value::String(text) => self.expand_string(text, event, depth),
            _ => {
                self.charge_node(depth)?;
                self.charge_scalar(value)?;
                Ok(value.clone())
            }
        }
    }

    fn expand_string(
        &mut self,
        text: &str,
        event: &SharedMcpEvent<'_>,
        depth: usize,
    ) -> Result<Value> {
        self.check_deadline()?;
        self.template_bytes_left = self
            .template_bytes_left
            .checked_sub(text.len())
            .context("MCP hook input exceeds the 1 MiB template text limit")?;
        let mut captures = placeholder_pattern().captures_iter(text);
        let Some(first) = captures.next() else {
            self.charge_node(depth)?;
            self.charge_string(text)?;
            return Ok(Value::String(text.to_owned()));
        };
        let found = first.get_match();
        if found.as_str().len() == text.len() && first.name("escape").is_none() {
            let value = resolve_path(event, &first["path"], self)?;
            self.charge_value(value.as_ref(), depth)?;
            return Ok(value.as_ref().clone());
        }
        self.charge_node(depth)?;
        let mut result = String::new();
        let mut end = 0;
        let limit = self.bytes_left.saturating_sub(2); // surrounding quotes
        for capture in std::iter::once(first).chain(captures) {
            self.check_deadline()?;
            let found = capture.get_match();
            append_fragment(&mut result, &text[end..found.start()], limit)?;
            if capture.name("escape").is_some() {
                append_fragment(&mut result, &found.as_str()[1..], limit)?;
            } else {
                let value = resolve_path(event, &capture["path"], self)?;
                match value.as_ref() {
                    Value::String(part) => append_fragment(&mut result, part, limit)?,
                    _ => {
                        let mut fragment = Self::new(self.deadline, limit - result.len());
                        fragment.charge_value(value.as_ref(), 0)?;
                        append_fragment(&mut result, &serde_json::to_string(value.as_ref())?, limit)?;
                    }
                }
            }
            end = found.end();
        }
        append_fragment(&mut result, &text[end..], limit)?;
        self.charge_string(&result)?;
        Ok(Value::String(result))
    }
}

fn append_fragment(result: &mut String, text: &str, limit: usize) -> Result<()> {
    ensure!(
        text.len() <= limit - result.len(),
        EXPANDED_JSON_LIMIT_MESSAGE
    );
    result.push_str(text);
    Ok(())
}

/// In MCP input string values, ${field} substitutes an event value and
/// $${field} yields literal ${field}. Backslashes remain unchanged.
fn placeholder_pattern() -> &'static Regex {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?P<escape>\$)?\$\{(?P<path>[^{}]+)\}")
            .unwrap_or_else(|_| unreachable!("static hook placeholder pattern"))
    });
    &PATTERN
}

fn resolve_path(
    event: &SharedMcpEvent<'_>,
    path: &str,
    budget: &InputBudget,
) -> Result<Arc<Value>> {
    // Literal-only (including escaped) templates never reach the lazy parse.
    budget.check_deadline()?;
    event.resolve(path, budget)
}

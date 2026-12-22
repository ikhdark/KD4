//! TypeScript filtering, declaration scanning, and generated-file post-processing.

use super::EXPERIMENTAL_LOGIN_ACCOUNT_TAGS;
use super::LOGIN_ACCOUNT_PARAMS;
use super::LOGIN_ACCOUNT_TAG;
use super::experimental_method_types;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use codex_app_server_protocol_types as types;
use serde_json::json;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use types::experimental_fields;
use types::schema_support::EXPERIMENTAL_CLIENT_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_METHODS;
use types::schema_support::EXPERIMENTAL_SERVER_NOTIFICATION_METHODS;

const GENERATED_TS_HEADER: &str = "// GENERATED CODE! DO NOT MODIFY BY HAND!\n\n";

// Support up to 64 MiB per TypeScript file without an unbounded allocation.
const MAX_TYPESCRIPT_HEADER_INPUT_BYTES: u64 = 64 * 1024 * 1024;

fn remove_generated_type_files(
    out_dir: &Path,
    type_names: &HashSet<String>,
    extension: &str,
) -> Result<()> {
    for type_name in type_names {
        for subdir in ["", "v1", "v2"] {
            let path = if subdir.is_empty() {
                out_dir.join(format!("{type_name}.{extension}"))
            } else {
                out_dir
                    .join(subdir)
                    .join(format!("{type_name}.{extension}"))
            };
            if path.exists() {
                fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn trim_trailing_line_whitespace(content: &str) -> String {
    let mut trimmed = String::with_capacity(content.len());
    for line in content.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (line, "")
        };
        trimmed.push_str(body.trim_end_matches([' ', '\t']));
        trimmed.push_str(ending);
    }
    trimmed
}

// ts-rs emits the shared payload shapes. Narrow only the messages whose wire
// contracts constrain those shapes, keeping the generated fields and imports.
pub(super) fn apply_wire_constraints(v2: &Path, experimental_api: bool) -> Result<()> {
    let root = v2.parent().context("missing protocol export root")?;
    for name in ["ClientRequest", "ServerRequest", "ClientNotification", "ServerNotification"] {
        let path = root.join(format!("{name}.ts"));
        let content = fs::read_to_string(&path)?;
        let (prefix, body, suffix) = split_type_alias(&content)
            .with_context(|| format!("Expected a generated type alias for {name}"))?;
        let fields = if name.ends_with("Request") {
            r#"trace?: import("./W3cTraceContext").W3cTraceContext | null"#
        } else {
            "id?: never"
        };
        fs::write(path, format!("{prefix}({body}) & {{ {fields}, result?: never, error?: never }}{suffix}"))?;
    }
    let stdin = "({ deltaBase64: string } | { closeStdin: true })";
    let marketplace = "({ marketplacePath: string, remoteMarketplaceName?: null } | { marketplacePath?: null, remoteMarketplaceName: string })";
    let hook_scope = format!(
        "({{ run: {{ scope: {} }} }} | {{ run: {{ scope: {} }}, turnId: string }})",
        json!(types::HookScope::Thread),
        json!(types::HookScope::Turn),
    );
    let hook_preview = format!(
        "{hook_scope} & {{ run: {{ status: {}, entries: [], completedAt: null, durationMs: null }} }}",
        json!(types::HookRunStatus::Running),
    );
    let output_read = format!(
        "({{ status: {}, dataBase64: string, captureComplete: boolean }} | {{ status: {} | {}, dataBase64: null, captureComplete: null, nextCursor: null }})",
        json!(types::ThreadCommandOutputReadStatus::Available),
        json!(types::ThreadCommandOutputReadStatus::Incomplete),
        json!(types::ThreadCommandOutputReadStatus::Unavailable),
    );
    let completed_turn = format!(
        r#"{{ turn: {{ status: Exclude<Turn["status"], {}> }} }}"#,
        json!(types::TurnStatus::InProgress),
    );
    let completed_item = format!(
        r#"{{ item: Exclude<ThreadItem, {{ type: "mcpToolCall" }}> | (Extract<ThreadItem, {{ type: "mcpToolCall" }}> & {{ status: Exclude<Extract<ThreadItem, {{ type: "mcpToolCall" }}>["status"], {}> }}) }}"#,
        json!(types::McpToolCallStatus::InProgress),
    );
    let accept = json!(types::McpServerElicitationAction::Accept);
    let elicitation = format!(
        "({{ action: {accept} }} | {{ action: Exclude<McpServerElicitationAction, {accept}>, content?: null }})"
    );
    let settings = format!(
        "disabledPluginIds?: [] | null, collaborationMode?: {{ mode: {}, settings: {{ model?: string | null, reasoning_effort?: ReasoningEffort | null }} }} | null",
        json!(types::ModeKind::Default),
    );
    let turn_start = format!("{{ toolOutput?: null, {settings} }}");
    let thread_settings = format!("{{ {settings} }}");
    let nonempty_input = "{ input: [SubmittedUserInput, ...SubmittedUserInput[]] }";
    let stable = [
        ("ThreadCommandOutputReadResponse", output_read.as_str()),
        // Preserve the existing internal desktop/cloud binding, without making
        // an omitted serde-default bool mandatory for ordinary clients.
        ("ThreadStartParams", "{ ephemeral?: false | null, disabledPluginIds?: [] | null, /** @internal */ experimentalRawEvents?: boolean }"),
        ("ThreadForkParams", "{ ephemeral?: false | null }"),
        ("ThreadResumeParams", r#"{ history?: Array<Exclude<ResponseItem, { type: "other" }>> | null }"#),
        ("TurnStartParams", turn_start.as_str()),
        ("ThreadMetadataUpdateParams", "{ daybreakEnabled?: null }"),
        ("McpResourceReadParams", "{ originCallId?: null, target?: null, connectorId?: null }"),
        ("ThreadQueueAddParams", nonempty_input),
        ("ThreadQueueReplaceParams", nonempty_input),
        ("ThreadQueueUpdateParams", nonempty_input),
        (
            "TurnSteerParams",
            concat!(
                "{ input: [SubmittedUserInput, ...SubmittedUserInput[]], toolOutput?: null }",
                " & ({ queuedSubmissionId?: null, expectedRevision?: null }",
                " | { queuedSubmissionId: string, expectedRevision: number })",
            ),
        ),
        (
            "ThreadInjectItemsParams",
            r#"{ items: [Exclude<InjectedResponseItem, { type: "other" | "compaction_trigger" }>, ...Exclude<InjectedResponseItem, { type: "other" | "compaction_trigger" }>[]] }"#,
        ),
        ("ThreadListParams", "({ parentThreadId?: null } | { ancestorThreadId?: null })"),
        ("ProjectListParams", "({ sortKey: ProjectSortKey } | { sortDirection?: null })"),
        ("ConfigReadParams", "{ explainPaths?: [string, ...string[]] | null }"),
        (
            "CommandExecParams",
            concat!(
                "{ command: [string, ...string[]] }",
                " & ({ processId: string } | { tty?: false, streamStdin?: false, streamStdoutStderr?: false, disableTimeout?: false })",
                " & ({ tty: true } | { size?: null })",
                " & ({ disableTimeout?: false } | { timeoutMs?: null })",
                " & ({ disableOutputCap?: false } | { outputBytesCap?: null })",
            ),
        ),
        (
            "CommandExecutionRequestApprovalParams",
            "{ availableDecisions?: [CommandExecutionApprovalDecision, ...CommandExecutionApprovalDecision[]] | null }",
        ),
        ("TurnCompletedNotification", completed_turn.as_str()),
        ("ItemCompletedNotification", completed_item.as_str()),
        ("McpServerElicitationRequestResponse", elicitation.as_str()),
        ("HookStartedNotification", hook_preview.as_str()),
        ("HookCompletedNotification", hook_scope.as_str()),
        ("PluginReadParams", marketplace),
        ("PluginInstallParams", marketplace),
        (
            "PluginShareSaveParams",
            "({ remotePluginId?: null } | { remotePluginId: string, discoverability?: null, shareTargets?: null })",
        ),
        ("CommandExecWriteParams", stdin),
        (
            "McpServerStatus",
            "{ tools: Record<string, Tool & { inputSchema: Record<string, unknown>, outputSchema?: Record<string, unknown> | null }> }",
        ),
    ];
    let experimental = [
        ("ThreadSettingsUpdateParams", thread_settings.as_str()),
        ("ProcessWriteStdinParams", stdin),
        (
            "ProcessSpawnParams",
            "{ command: [string, ...string[]] } & ({ tty: true } | { size?: null })",
        ),
    ];
    let constraints = stable.iter().chain(experimental.iter().filter(|_| experimental_api));
    for &(name, constraint) in constraints {
        let path = v2.join(format!("{name}.ts"));
        let content = fs::read_to_string(&path)?;
        let (prefix, body, suffix) = split_type_alias(&content)
            .with_context(|| format!("Expected a generated type alias for {name}"))?;
        let legacy = super::legacy_permission_fields(name)
            .map(|fields| {
                let fields = fields.map(|(key, value)| format!("{key}?: {value} | null")).join(", ");
                format!(" & {{ {fields} }}")
            })
            .unwrap_or_default();
        fs::write(path, format!("{prefix}{body} & {constraint}{legacy}{suffix}"))?;
    }
    Ok(())
}

pub(super) fn filter_experimental_ts(out_dir: &Path) -> Result<()> {
    let registered_fields = experimental_fields();
    let experimental_method_types = experimental_method_types();
    // Filter the generated method unions and types with `#[experimental(...)]` fields.
    for (file, methods) in [
        ("ClientRequest.ts", EXPERIMENTAL_CLIENT_METHODS),
        ("ServerRequest.ts", EXPERIMENTAL_SERVER_METHODS),
        ("ServerNotification.ts", EXPERIMENTAL_SERVER_NOTIFICATION_METHODS),
    ] {
        filter_tagged_union_ts(&out_dir.join(file), "method", methods)?;
    }
    filter_tagged_union_ts(
        &out_dir.join("v2").join(format!("{LOGIN_ACCOUNT_PARAMS}.ts")),
        LOGIN_ACCOUNT_TAG,
        EXPERIMENTAL_LOGIN_ACCOUNT_TAGS,
    )?;
    filter_experimental_type_fields_ts(out_dir, &registered_fields)?;
    remove_generated_type_files(out_dir, &experimental_method_types, "ts")?;
    Ok(())
}


/// Removes experimental arms from an internally tagged union.
fn filter_tagged_union_ts(path: &Path, tag_name: &str, excluded: &[&str]) -> Result<()> {
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let content = filter_tagged_union_ts_contents(content, tag_name, excluded)
        .with_context(|| format!("Failed to filter {}", path.display()))?;
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn filter_tagged_union_ts_contents(
    content: String,
    tag_name: &str,
    excluded: &[&str],
) -> Result<String> {
    let (prefix, body, suffix) =
        split_type_alias(&content).context("cannot parse generated tagged union type alias")?;
    let excluded: HashSet<&str> = excluded
        .iter()
        .copied()
        .filter(|tag| !tag.is_empty())
        .collect();
    let filtered_arms: Vec<String> = split_top_level(&body, '|')
        .into_iter()
        .filter(|arm| {
            extract_tag_from_arm(arm, tag_name).is_none_or(|tag| !excluded.contains(tag.as_str()))
        })
        .collect();
    let new_body = if filtered_arms.is_empty() {
        "never".to_string()
    } else {
        filtered_arms.join(" | ")
    };
    Ok(prune_unused_type_imports(format!(
        "{prefix}{new_body}{suffix}"
    )))
}

/// Removes experimental properties from generated TypeScript type files.
fn filter_experimental_type_fields_ts(
    out_dir: &Path,
    experimental_fields: &[&'static types::ExperimentalField],
) -> Result<()> {
    let mut fields_by_type_name: HashMap<String, HashSet<String>> = HashMap::new();
    for field in experimental_fields {
        fields_by_type_name
            .entry(field.type_name.to_string())
            .or_default()
            .insert(field.field_name.to_string());
    }
    if fields_by_type_name.is_empty() {
        return Ok(());
    }

    for path in ts_files_in_recursive(out_dir)? {
        let Some(type_name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(experimental_field_names) = fields_by_type_name.get(type_name) else {
            continue;
        };
        filter_experimental_fields_in_ts_file(&path, experimental_field_names)?;
    }

    Ok(())
}

fn filter_experimental_fields_in_ts_file(
    path: &Path,
    experimental_field_names: &HashSet<String>,
) -> Result<()> {
    let mut content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    content = filter_experimental_type_fields_ts_contents(content, experimental_field_names)?;
    fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

fn filter_experimental_type_fields_ts_contents(
    mut content: String,
    experimental_field_names: &HashSet<String>,
) -> Result<String> {
    let mut spans = Vec::new();
    let (open, close) = type_body_brace_span(&content)
        .context("cannot parse generated type with experimental fields")?;
    spans.push((open, close));
    let mut offset = close + 1;
    while let Some((open, close)) = find_top_level_brace_span(&content[offset..]) {
        spans.push((offset + open, offset + close));
        offset += close + 1;
    }
    // Work backwards so removing a field cannot invalidate subsequent offsets.
    for (open_brace, close_brace) in spans.into_iter().rev() {
        let inner = &content[open_brace + 1..close_brace];
        let filtered_fields: Vec<String> = split_top_level_multi(inner, &[',', ';'])
            .into_iter()
            .filter(|field| {
                let field = strip_leading_block_comments(field);
                parse_property_name(field)
                    .is_none_or(|name| !experimental_field_names.contains(name.as_str()))
            })
            .collect();
        content.replace_range(open_brace + 1..close_brace, &filtered_fields.join(", "));
    }
    Ok(prune_unused_type_imports(content))
}

fn prune_unused_type_imports(content: String) -> String {
    let Some((declaration, _)) = type_declaration_start(&content) else {
        return content;
    };
    let mut identifiers = HashSet::new();
    let mut state = ScanState::default();
    let mut start = None;
    let scope = &content[declaration..];
    for (index, ch) in scope
        .char_indices()
        .chain(std::iter::once((scope.len(), ' ')))
    {
        if !state.in_ignored_syntax() && is_ident_char(ch) {
            start.get_or_insert(index);
        } else if let Some(start) = start.take() {
            identifiers.insert(&scope[start..index]);
        }
        state.observe(ch);
    }
    let trailing_newline = content.ends_with('\n');
    let mut lines = Vec::new();
    for line in content.lines() {
        if let Some(type_name) = parse_imported_type_name(line)
            && !identifiers.contains(type_name)
        {
            continue;
        }
        lines.push(line);
    }

    let mut rewritten = lines.join("\n");
    if trailing_newline {
        rewritten.push('\n');
    }
    rewritten
}

fn parse_imported_type_name(line: &str) -> Option<&str> {
    let line = line.trim();
    let rest = line.strip_prefix("import type {")?;
    let (type_name, _) = rest.split_once("} from ")?;
    let type_name = type_name.trim();
    if type_name.is_empty() || type_name.contains(',') || type_name.contains(" as ") {
        return None;
    }
    Some(type_name)
}

// Restrict parsing to a real generated declaration, ignoring examples in comments.
fn type_declaration_start(content: &str) -> Option<(usize, bool)> {
    let mut state = ScanState::default();
    for (index, ch) in content.char_indices() {
        if !state.in_ignored_syntax()
            && state.depth.is_top_level()
            && (index == 0
                || !content[..index]
                    .chars()
                    .next_back()
                    .is_some_and(is_ident_char))
        {
            if content[index..].starts_with("export type ") {
                return Some((index, false));
            }
            if content[index..].starts_with("export interface ") {
                return Some((index, true));
            }
        }
        state.observe(ch);
    }
    None
}

fn top_level_char(input: &str, target: char) -> Option<usize> {
    let mut state = ScanState::default();
    for (index, ch) in input.char_indices() {
        if !state.in_ignored_syntax() && state.depth.is_top_level() && ch == target {
            return Some(index);
        }
        state.observe(ch);
    }
    None
}

fn split_type_alias(content: &str) -> Option<(String, String, String)> {
    let (start, interface) = type_declaration_start(content)?;
    if interface {
        return None;
    }
    let eq_index = start + top_level_char(&content[start..], '=')?;
    let semi_index = eq_index + 1 + top_level_char(&content[eq_index + 1..], ';')?;
    Some((
        content[..eq_index + 1].to_string(),
        content[eq_index + 1..semi_index].to_string(),
        content[semi_index..].to_string(),
    ))
}

fn type_body_brace_span(content: &str) -> Option<(usize, usize)> {
    let (start, interface) = type_declaration_start(content)?;
    let body_start = if interface {
        start + "export interface ".len()
    } else {
        start + top_level_char(&content[start..], '=')? + 1
    };
    let (open, close) = find_top_level_brace_span(&content[body_start..])?;
    Some((body_start + open, body_start + close))
}

fn find_top_level_brace_span(input: &str) -> Option<(usize, usize)> {
    let mut state = ScanState::default();
    let mut open_index = None;
    for (index, ch) in input.char_indices() {
        if !state.in_ignored_syntax() && ch == '{' && state.depth.is_top_level() {
            open_index = Some(index);
        }
        state.observe(ch);
        if !state.in_ignored_syntax()
            && ch == '}'
            && state.depth.is_top_level()
            && let Some(open) = open_index
        {
            return Some((open, index));
        }
    }
    None
}

fn split_top_level(input: &str, delimiter: char) -> Vec<String> {
    split_top_level_multi(input, &[delimiter])
}

fn split_top_level_multi(input: &str, delimiters: &[char]) -> Vec<String> {
    let mut state = ScanState::default();
    let mut start = 0usize;
    let mut parts = Vec::new();
    for (index, ch) in input.char_indices() {
        if !state.in_ignored_syntax() && state.depth.is_top_level() && delimiters.contains(&ch) {
            let part = input[start..index].trim();
            if !part.is_empty() {
                parts.push(part.to_string());
            }
            start = index + ch.len_utf8();
        }
        state.observe(ch);
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

fn extract_tag_from_arm(arm: &str, tag_name: &str) -> Option<String> {
    let (open, close) = find_top_level_brace_span(arm)?;
    let inner = &arm[open + 1..close];
    for field in split_top_level(inner, ',') {
        let Some((name, value)) = parse_property(field.as_str()) else {
            continue;
        };
        if name != tag_name {
            continue;
        }
        let value = value.trim_start();
        let (literal, _) = parse_string_literal(value)?;
        return Some(literal);
    }
    None
}

fn parse_property(input: &str) -> Option<(String, &str)> {
    let name = parse_property_name(input)?;
    let colon_index = input.find(':')?;
    Some((name, input[colon_index + 1..].trim_start()))
}

fn strip_leading_block_comments(input: &str) -> &str {
    let mut rest = input.trim_start();
    loop {
        let Some(after_prefix) = rest.strip_prefix("/*") else {
            return rest;
        };
        let Some(end_rel) = after_prefix.find("*/") else {
            return rest;
        };
        rest = after_prefix[end_rel + 2..].trim_start();
    }
}

fn parse_property_name(input: &str) -> Option<String> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((literal, consumed)) = parse_string_literal(trimmed) {
        let rest = trimmed[consumed..].trim_start();
        let rest = rest.strip_prefix('?').unwrap_or(rest).trim_start();
        if rest.starts_with(':') {
            return Some(literal);
        }
        return None;
    }

    let mut end = 0usize;
    for (index, ch) in trimmed.char_indices() {
        if !is_ident_char(ch) {
            break;
        }
        end = index + ch.len_utf8();
    }
    if end == 0 {
        return None;
    }
    let name = &trimmed[..end];
    let rest = trimmed[end..].trim_start();
    let rest = if let Some(stripped) = rest.strip_prefix('?') {
        stripped.trim_start()
    } else {
        rest
    };
    if rest.starts_with(':') {
        return Some(name.to_string());
    }
    None
}

fn parse_string_literal(input: &str) -> Option<(String, usize)> {
    let mut chars = input.char_indices();
    let (start_index, quote) = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut escape = false;
    for (index, ch) in chars {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' {
            escape = true;
            continue;
        }
        if ch == quote {
            let literal = input[start_index + 1..index].to_string();
            let consumed = index + ch.len_utf8();
            return Some((literal, consumed));
        }
    }
    None
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

#[derive(Default)]
struct ScanState {
    depth: Depth,
    string_delim: Option<char>,
    escape: bool,
    block_comment: bool,
    line_comment: bool,
    previous_char: Option<char>,
}

impl ScanState {
    fn observe(&mut self, ch: char) {
        if self.line_comment {
            if ch == '\n' {
                self.line_comment = false;
            }
            self.previous_char = Some(ch);
            return;
        }

        if self.block_comment {
            if self.previous_char == Some('*') && ch == '/' {
                self.block_comment = false;
                self.previous_char = None;
            } else {
                self.previous_char = Some(ch);
            }
            return;
        }

        if let Some(delim) = self.string_delim {
            if self.escape {
                self.escape = false;
                self.previous_char = Some(ch);
                return;
            }
            if ch == '\\' {
                self.escape = true;
                self.previous_char = Some(ch);
                return;
            }
            if ch == delim {
                self.string_delim = None;
            }
            self.previous_char = Some(ch);
            return;
        }

        if self.previous_char == Some('/') && ch == '/' {
            self.line_comment = true;
            self.previous_char = Some(ch);
            return;
        }

        if self.previous_char == Some('/') && ch == '*' {
            self.block_comment = true;
            self.previous_char = Some(ch);
            return;
        }

        match ch {
            '"' | '\'' => {
                self.string_delim = Some(ch);
            }
            '{' => self.depth.brace += 1,
            '}' => self.depth.brace = (self.depth.brace - 1).max(0),
            '[' => self.depth.bracket += 1,
            ']' => self.depth.bracket = (self.depth.bracket - 1).max(0),
            '(' => self.depth.paren += 1,
            ')' => self.depth.paren = (self.depth.paren - 1).max(0),
            '<' => self.depth.angle += 1,
            '>' if self.depth.angle > 0 => {
                self.depth.angle -= 1;
            }
            _ => {}
        }
        self.previous_char = Some(ch);
    }

    fn in_ignored_syntax(&self) -> bool {
        self.string_delim.is_some() || self.block_comment || self.line_comment
    }
}

#[derive(Default)]
struct Depth {
    brace: i32,
    bracket: i32,
    paren: i32,
    angle: i32,
}

impl Depth {
    fn is_top_level(&self) -> bool {
        self.brace == 0 && self.bracket == 0 && self.paren == 0 && self.angle == 0
    }
}

pub(super) fn prepare_ts_with_header(path: &Path, normalize: bool) -> Result<()> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .with_context(|| format!("Failed to open {} for reading", path.display()))?
        .take(MAX_TYPESCRIPT_HEADER_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if bytes.len() as u64 > MAX_TYPESCRIPT_HEADER_INPUT_BYTES {
        return Err(anyhow!(
            "TypeScript file {} exceeds the {MAX_TYPESCRIPT_HEADER_INPUT_BYTES}-byte header processing limit",
            path.display()
        ));
    }
    let content = String::from_utf8(bytes)
        .with_context(|| format!("Failed to read {} as UTF-8", path.display()))?;

    if normalize {
        if content.starts_with(GENERATED_TS_HEADER) {
            return write_normalized_ts(path, &content);
        }
        let mut with_header = String::with_capacity(GENERATED_TS_HEADER.len() + content.len());
        with_header.push_str(GENERATED_TS_HEADER);
        with_header.push_str(&content);
        return fs::write(path, normalized_ts(&with_header))
            .with_context(|| format!("Failed to write {}", path.display()));
    }

    if content.starts_with(GENERATED_TS_HEADER) {
        return Ok(());
    }

    let mut f = fs::File::create(path)
        .with_context(|| format!("Failed to open {} for writing", path.display()))?;
    f.write_all(GENERATED_TS_HEADER.as_bytes())
        .with_context(|| format!("Failed to write header to {}", path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write content to {}", path.display()))?;
    Ok(())
}

fn ts_files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in
        fs::read_dir(dir).with_context(|| format!("Failed to read dir {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension() == Some(OsStr::new("ts")) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn ts_files_in_recursive(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in
            fs::read_dir(&d).with_context(|| format!("Failed to read dir {}", d.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            anyhow::ensure!(!kind.is_symlink(), "linked TypeScript output is not supported: {}", path.display());
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() && path.extension() == Some(OsStr::new("ts")) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

// ts-rs can print member JSDoc on the same line as the preceding property
// separator. TypeScript then treats it as trivia instead of member docs.
fn attach_member_jsdoc(content: &str) -> Option<String> {
    if !content.contains("/**\n") {
        return None;
    }
    let (declaration, _) = type_declaration_start(content)?;
    let mut state = ScanState::default();
    let mut output = None;
    let mut start = 0;
    for (offset, ch) in content[declaration..].char_indices() {
        let index = declaration + offset;
        if ch == '/'
            && state.depth.brace > 0
            && !state.in_ignored_syntax()
            && content[index..].starts_with("/**\n")
        {
            let before = content[..index].trim_end_matches([' ', '\t']);
            if before.ends_with(['{', ',', ';']) {
                let output = output.get_or_insert_with(|| String::with_capacity(content.len()));
                output.push_str(&content[start..before.len()]);
                output.push('\n');
                start = index;
            }
        }
        state.observe(ch);
    }

    let mut output = output?;
    output.push_str(&content[start..]);
    Some(output)
}

pub(super) fn normalize_ts_files(paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        write_normalized_ts(path, &content)?;
    }
    Ok(())
}

fn normalized_ts(content: &str) -> String {
    let documented = attach_member_jsdoc(content);
    trim_trailing_line_whitespace(documented.as_deref().unwrap_or(content))
}

fn write_normalized_ts(path: &Path, content: &str) -> Result<()> {
    let normalized = normalized_ts(content);
    if normalized != content {
        fs::write(path, normalized)
            .with_context(|| format!("Failed to write {}", path.display()))?;
    }
    Ok(())
}

/// Generate an index.ts file that re-exports all generated types.
/// Only the root index has a child v2 namespace to enumerate.
pub(super) fn generate_index_ts(out_dir: &Path, v2_out_dir: Option<&Path>) -> Result<PathBuf> {
    let files = ts_files_in(out_dir)?;
    let has_v2_ts = match v2_out_dir {
        Some(dir) => !ts_files_in(dir)?.is_empty(),
        None => false,
    };
    let mut content = generated_index_ts_with_header(index_ts_entries(
        &files.iter().map(PathBuf::as_path).collect::<Vec<_>>(),
        has_v2_ts,
    ));

    if out_dir.join("serde_json/JsonValue.ts").is_file() {
        content.push_str("export type { JsonValue } from \"./serde_json/JsonValue\";\n");
    }
    let index_path = out_dir.join("index.ts");
    let mut f = fs::File::create(&index_path)
        .with_context(|| format!("Failed to create {}", index_path.display()))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write {}", index_path.display()))?;
    Ok(index_path)
}


fn generated_index_ts_with_header(content: String) -> String {
    let mut with_header = String::with_capacity(GENERATED_TS_HEADER.len() + content.len());
    with_header.push_str(GENERATED_TS_HEADER);
    with_header.push_str(&content);
    with_header
}

fn index_ts_entries(paths: &[&Path], has_v2_ts: bool) -> String {
    let mut stems: Vec<String> = paths
        .iter()
        .filter(|path| path.extension() == Some(OsStr::new("ts")))
        .filter_map(|path| {
            let stem = path.file_stem()?.to_string_lossy().into_owned();
            if stem == "index" { None } else { Some(stem) }
        })
        .filter(|stem| stem != "EventMsg")
        .collect();
    stems.sort();
    stems.dedup();

    let mut entries = String::new();
    for name in stems {
        let _ = writeln!(entries, "export type {{ {name} }} from \"./{name}\";");
    }
    if has_v2_ts {
        entries.push_str("export type * as v2 from \"./v2\";\n");
    }
    entries
}


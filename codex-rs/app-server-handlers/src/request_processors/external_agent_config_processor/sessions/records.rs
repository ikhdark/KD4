use super::super::files::check_cancel;
use super::ConversationMessage;
use super::ExternalAgentSessionMigration;
use super::MessageRole;
use super::title::IMPORTED_SESSION_FALLBACK_TITLE;
use super::title::SessionTitleCandidates;
use super::title::fallback_title_from_user_message;
use super::truncate;
use codex_file_system::open_regular_file_for_read;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

const NOTE_MAX_LEN: usize = 2_000;
const TOOL_NAME_MAX_LEN: usize = 120;
const TOOL_ID_MAX_LEN: usize = 200;
const TOOL_RESULT_MAX_LEN: usize = 4_000;
const SESSION_MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;
const SESSION_HASH_BUFFER_SIZE: usize = 64 * 1024;
const SESSION_CWD_ALIAS_LIMIT: usize = 32;
const SESSION_CWD_ALIAS_BYTE_LIMIT: usize = 64 * 1024;
const SESSION_MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const SESSION_MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const SESSION_MAX_MESSAGES: usize = 100_000;
const EXTERNAL_AGENT_TOOL_CALL_TAG: &str = "external_agent_tool_call";
const EXTERNAL_AGENT_TOOL_RESULT_TAG: &str = "external_agent_tool_result";

pub struct SessionSummary {
    pub migration: ExternalAgentSessionMigration,
}

pub(super) struct ParsedSessionImport {
    pub cwd: Option<PathBuf>,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub messages: Vec<ConversationMessage>,
    pub content_sha256: String,
}

pub fn summarize_session(
    root: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> io::Result<Option<SessionSummary>> {
    let Some(parsed) = read_session(root, path, cancellation, ReadMode::Summary)? else {
        return Ok(None);
    };
    let Some(cwd) = parsed.cwd else {
        return Ok(None);
    };
    // Detection requires at least one timestamped conversation message. Direct
    // imports historically allow untimestamped messages.
    if !parsed.saw_user_message || !parsed.saw_timestamp {
        return Ok(None);
    }
    Ok(Some(SessionSummary {
        migration: ExternalAgentSessionMigration {
            path: path.to_path_buf(),
            cwd,
            title: SessionTitleCandidates {
                custom_title: parsed.custom_title,
                ai_title: parsed.ai_title,
                fallback_title: Some(
                    parsed
                        .fallback_title
                        .unwrap_or_else(|| IMPORTED_SESSION_FALLBACK_TITLE.to_string()),
                ),
            }
            .select(),
        },
    }))
}

pub(super) fn read_session_import(
    root: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> io::Result<ParsedSessionImport> {
    let Some(parsed) = read_session(root, path, cancellation, ReadMode::Import)? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "external agent session was superseded by a continuation",
        ));
    };
    Ok(ParsedSessionImport {
        cwd: parsed.cwd,
        custom_title: parsed.custom_title,
        ai_title: parsed.ai_title,
        messages: parsed.messages,
        content_sha256: hex::encode(parsed.hasher.finalize()),
    })
}

#[derive(Clone, Copy)]
enum ReadMode {
    Summary,
    Import,
}

#[derive(Default)]
struct ParsedSession {
    cwd: Option<PathBuf>,
    custom_title: Option<String>,
    ai_title: Option<String>,
    fallback_title: Option<String>,
    saw_user_message: bool,
    saw_timestamp: bool,
    messages: Vec<ConversationMessage>,
    hasher: Sha256,
}

fn read_session(
    root: &Path,
    path: &Path,
    cancellation: &CancellationToken,
    mode: ReadMode,
) -> io::Result<Option<ParsedSession>> {
    check_cancel(cancellation)?;
    let file = open_session_source(root, path)?;
    // Apply the total budget below the buffer, including any read-ahead.
    let mut reader = BufReader::new(file.take(SESSION_MAX_INPUT_BYTES + 1));
    let mut parsed = ParsedSession::default();
    let mut cwd = ConversationCwd::default();
    let mut line = String::new();
    let mut input_bytes = 0;
    let mut message_bytes = 0usize;
    let mut message_count = 0;
    loop {
        check_cancel(cancellation)?;
        line.clear();
        if read_session_line(&mut reader, &mut line, &mut input_bytes)? == 0 {
            break;
        }
        if matches!(mode, ReadMode::Import) {
            parsed.hasher.update(line.as_bytes());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut record = serde_json::from_str::<JsonValue>(trimmed).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid session JSON record: {error}"),
            )
        })?;
        // Backgrounding replaces this session with a continuation that includes
        // its history. Reject the predecessor before any import reservation.
        if is_superseded(&record) {
            return Ok(None);
        }
        if let Some(title) = custom_title_from_record(&record) {
            parsed.custom_title = Some(title.to_string());
        }
        if let Some(title) = ai_title_from_record(&record) {
            parsed.ai_title = Some(title.to_string());
        }
        let Some(role) = conversation_message_role(&record) else {
            continue;
        };
        cwd.observe(&record)?;
        let Some(message) = conversation_message_from_owned_record(&mut record, role) else {
            continue;
        };
        // Budget the exact UTF-8 bytes and records retained by conversion. In
        // summary mode, drop each converted message rather than storing history.
        message_count += 1;
        message_bytes = message_bytes.saturating_add(message.text.len());
        if message_count > SESSION_MAX_MESSAGES || message_bytes > SESSION_MAX_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session conversation exceeds the import resource budget",
            ));
        }
        match mode {
            ReadMode::Import => parsed.messages.push(message),
            ReadMode::Summary => {
                parsed.saw_timestamp |= message.timestamp.is_some();
                if role == MessageRole::User {
                    parsed.saw_user_message = true;
                    if parsed.fallback_title.is_none() {
                        parsed.fallback_title = fallback_title_from_user_message(&message.text);
                    }
                }
            }
        }
    }
    parsed.cwd = cwd.selected;
    Ok(Some(parsed))
}

fn is_superseded(record: &JsonValue) -> bool {
    record.get("type").and_then(JsonValue::as_str) == Some("continued-in")
        && record
            .get("continuedInSessionId")
            .and_then(JsonValue::as_str)
            .is_some_and(|id| !id.trim().is_empty())
}

pub(super) fn validate_session_source(root: &Path, path: &Path) -> io::Result<()> {
    if !path.starts_with(root) || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
        return Err(outside_root_error());
    }
    Ok(())
}

fn outside_root_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "external agent session was not detected beneath .claude/projects",
    )
}

fn open_session_source(root: &Path, path: &Path) -> io::Result<File> {
    validate_session_source(root, path)?;
    // Reject special files before consuming data, including a FIFO substituted
    // after preflight on Unix. Canonical aliases to regular files remain valid.
    let (file, metadata) = open_regular_file_for_read(path)?;
    #[cfg(windows)]
    if !codex_file_system::resolved_file_path(&file)?.starts_with(root) {
        return Err(outside_root_error());
    }
    if metadata.len() > SESSION_MAX_INPUT_BYTES {
        return Err(session_input_budget_error());
    }
    Ok(file)
}

pub(super) fn session_content_sha256(
    root: &Path,
    path: &Path,
    cancellation: &CancellationToken,
) -> io::Result<String> {
    check_cancel(cancellation)?;
    let mut file = open_session_source(root, path)?.take(SESSION_MAX_INPUT_BYTES + 1);
    let mut hasher = Sha256::new();
    let mut buffer = [0; SESSION_HASH_BUFFER_SIZE];
    loop {
        check_cancel(cancellation)?;
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if file.limit() == 0 {
            return Err(session_input_budget_error());
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn read_session_line(
    reader: &mut impl BufRead,
    line: &mut String,
    input_bytes: &mut u64,
) -> io::Result<usize> {
    let bytes = reader
        .take(SESSION_MAX_RECORD_BYTES as u64 + 1)
        .read_line(line)?;
    *input_bytes += bytes as u64;
    if bytes > SESSION_MAX_RECORD_BYTES || *input_bytes > SESSION_MAX_INPUT_BYTES {
        return Err(session_input_budget_error());
    }
    Ok(bytes)
}

fn session_input_budget_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "session input exceeds the import resource budget",
    )
}

#[derive(Default)]
struct ConversationCwd {
    selected: Option<PathBuf>,
    aliases: HashSet<String>,
    alias_bytes: usize,
}

impl ConversationCwd {
    fn observe(&mut self, record: &JsonValue) -> io::Result<()> {
        let Some(raw) = record.get("cwd").and_then(JsonValue::as_str) else {
            return Ok(());
        };
        if self.aliases.contains(raw) {
            return Ok(());
        }
        let path = Path::new(raw);
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self
            .selected
            .as_ref()
            .is_some_and(|existing| existing != &resolved)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "main conversation contains conflicting working directories",
            ));
        }
        if self.selected.is_none() {
            self.selected = Some(resolved);
        }
        // Within a read, a cached spelling uses the first observed resolution
        // (even if canonicalization failed). Uncached aliases are still checked.
        if self.aliases.len() < SESSION_CWD_ALIAS_LIMIT
            && self.alias_bytes + raw.len() <= SESSION_CWD_ALIAS_BYTE_LIMIT
        {
            self.alias_bytes += raw.len();
            self.aliases.insert(raw.to_string());
        }
        Ok(())
    }
}

fn custom_title_from_record(record: &JsonValue) -> Option<&str> {
    title_from_record(record, "custom-title", "customTitle")
}

fn ai_title_from_record(record: &JsonValue) -> Option<&str> {
    title_from_record(record, "ai-title", "aiTitle")
}

fn title_from_record<'a>(record: &'a JsonValue, record_type: &str, field: &str) -> Option<&'a str> {
    (record.get("type").and_then(JsonValue::as_str) == Some(record_type))
        .then(|| record.get(field).and_then(JsonValue::as_str))
        .flatten()
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

// Shared eligibility and effective-role rules for discovery and import.
fn conversation_message_role(record: &JsonValue) -> Option<MessageRole> {
    let record_type = record.get("type")?.as_str()?;
    if !matches!(record_type, "assistant" | "user")
        || record.get("isMeta").and_then(JsonValue::as_bool) == Some(true)
        || record.get("isSidechain").and_then(JsonValue::as_bool) == Some(true)
    {
        return None;
    }
    let content = record.get("message")?.get("content")?;
    let mut has_content = false;
    let mut only_tool_result = true;
    if let Some(text) = content.as_str() {
        has_content = !text.trim().is_empty();
        only_tool_result = false;
    } else {
        for block in content.as_array().into_iter().flatten() {
            match block.get("type").and_then(JsonValue::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(JsonValue::as_str) {
                        has_content |= !text.trim().is_empty();
                        only_tool_result &= text.trim().is_empty();
                    }
                }
                Some("thinking") | None => {}
                Some("tool_result") => has_content = true,
                Some(_) => {
                    has_content = true;
                    only_tool_result = false;
                }
            }
        }
    }
    has_content.then_some(if record_type == "assistant" || only_tool_result {
        MessageRole::Assistant
    } else {
        MessageRole::User
    })
}

fn conversation_message_from_owned_record(
    record: &mut JsonValue,
    role: MessageRole,
) -> Option<ConversationMessage> {
    let timestamp = record
        .get("timestamp")
        .and_then(JsonValue::as_str)
        .and_then(parse_timestamp);
    let content = record.get_mut("message")?.get_mut("content")?.take();
    let extracted = match content {
        JsonValue::String(text) => {
            if text.trim().is_empty() {
                return None;
            }
            text
        }
        content => extract_message_text(&content)?,
    };
    Some(ConversationMessage {
        role,
        text: extracted,
        timestamp,
    })
}

fn extract_message_text(content: &JsonValue) -> Option<String> {
    let blocks = content.as_array()?;
    let mut parts = Vec::new();

    for block in blocks {
        let block_type = block.get("type").and_then(JsonValue::as_str);
        match block_type {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(JsonValue::as_str)
                    && !text.is_empty()
                {
                    parts.push(text.to_string());
                }
            }
            Some("tool_use") => {
                parts.push(tool_call_note(block));
            }
            Some("tool_result") => {
                parts.push(tool_result_note(block));
            }
            Some("thinking") => {}
            Some(other) => {
                parts.push(format!("[external unsupported block: {other}]"));
            }
            None => {}
        }
    }

    let text = parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if text.is_empty() { None } else { Some(text) }
}

fn tool_call_note(block: &JsonValue) -> String {
    let name = block
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown");
    let mut lines = Vec::new();
    if let Some(id) = tool_id_note(block, "id") {
        lines.push(id);
    }
    if let Some(input) = block.get("input")
        && input.is_object()
    {
        let input_start = lines.len();
        if let Some(description) = input.get("description").and_then(JsonValue::as_str) {
            lines.push(format!(
                "description: {}",
                truncate(description, NOTE_MAX_LEN)
            ));
        }
        if let Some(command) = input.get("command").and_then(JsonValue::as_str) {
            lines.push(format!("command: {}", truncate(command, NOTE_MAX_LEN)));
        }
        if let Some(file) = input
            .get("file_path")
            .or_else(|| input.get("file"))
            .and_then(JsonValue::as_str)
        {
            lines.push(format!("file: {}", truncate(file, NOTE_MAX_LEN)));
        }
        if lines.len() == input_start {
            lines.push(format!(
                "input: {}",
                truncate(&input.to_string(), NOTE_MAX_LEN)
            ));
        }
    } else if let Some(input) = block.get("input") {
        lines.push(format!(
            "input: {}",
            truncate(&input.to_string(), NOTE_MAX_LEN)
        ));
    }
    bounded_tool_call_note(name, &lines.join("\n"))
}

fn bounded_tool_call_note(name: &str, body: &str) -> String {
    let name = truncate(name, TOOL_NAME_MAX_LEN);
    let opening = format!("[{EXTERNAL_AGENT_TOOL_CALL_TAG}: {name}]");
    let closing = format!("[/{EXTERNAL_AGENT_TOOL_CALL_TAG}]");
    if body.is_empty() {
        return format!("{opening}\n{closing}");
    }
    let fixed_len = opening
        .chars()
        .count()
        .saturating_add(closing.chars().count())
        .saturating_add(2);
    let body = truncate(body, NOTE_MAX_LEN.saturating_sub(fixed_len));
    format!("{opening}\n{body}\n{closing}")
}

fn tool_result_note(block: &JsonValue) -> String {
    let label = if block.get("is_error").and_then(JsonValue::as_bool) == Some(true) {
        format!("[{EXTERNAL_AGENT_TOOL_RESULT_TAG}: error]")
    } else {
        format!("[{EXTERNAL_AGENT_TOOL_RESULT_TAG}]")
    };
    let text = tool_result_text(block.get("content"));
    let text = match tool_id_note(block, "tool_use_id") {
        Some(id) if text.is_empty() => id,
        Some(id) => format!("{id}\n{text}"),
        None => text,
    };
    if text.is_empty() {
        format!("{label}\n[/{EXTERNAL_AGENT_TOOL_RESULT_TAG}]")
    } else {
        format!("{label}\n{text}\n[/{EXTERNAL_AGENT_TOOL_RESULT_TAG}]")
    }
}

fn tool_id_note(block: &JsonValue, field: &str) -> Option<String> {
    let id = block.get(field)?.as_str()?;
    // Quote source IDs so embedded newlines cannot masquerade as note fields.
    let id = JsonValue::String(truncate(id, TOOL_ID_MAX_LEN));
    Some(format!("call_id: {id}"))
}

fn tool_result_text(content: Option<&JsonValue>) -> String {
    match content {
        Some(JsonValue::String(text)) => truncate(text, TOOL_RESULT_MAX_LEN),
        Some(JsonValue::Array(items)) => {
            let mut texts = items
                .iter()
                .filter_map(|item| item.get("text").and_then(JsonValue::as_str))
                .filter(|text| !text.is_empty());
            let first = texts.next().unwrap_or_default();
            let excerpt = first
                .chars()
                .chain(texts.flat_map(|text| std::iter::once('\n').chain(text.chars())))
                .take(TOOL_RESULT_MAX_LEN + 1)
                .collect::<String>();
            truncate(&excerpt, TOOL_RESULT_MAX_LEN)
        }
        _ => String::new(),
    }
}

fn parse_timestamp(timestamp: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|value| value.timestamp())
}


use std::process::Stdio;
use std::sync::Arc;

use serde::Serialize;

use crate::Hook;
use crate::HookEvent;
use crate::HookPayload;
use crate::HookResult;
use crate::command_from_argv;

/// Legacy notify payload appended as the final argv argument for backward compatibility.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum UserNotification<'a> {
    #[serde(rename_all = "kebab-case")]
    AgentTurnComplete {
        thread_id: String,
        turn_id: &'a str,
        cwd: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        client: Option<&'a str>,
        input_messages: &'a [String],
        last_assistant_message: Option<&'a str>,
    },
}

pub fn legacy_notify_json(payload: &HookPayload) -> Result<String, serde_json::Error> {
    let HookEvent::AfterAgent { event } = &payload.hook_event;
    serde_json::to_string(&legacy_notification(payload, event.last_assistant_message.as_deref()))
}

fn legacy_notification<'a>(
    payload: &'a HookPayload,
    last_assistant_message: Option<&'a str>,
) -> UserNotification<'a> {
    let HookEvent::AfterAgent { event } = &payload.hook_event;
    UserNotification::AgentTurnComplete {
        thread_id: event.thread_id.to_string(),
        turn_id: &event.turn_id,
        cwd: payload.cwd.display().to_string(),
        client: payload.client.as_deref(),
        input_messages: &event.input_messages,
        last_assistant_message,
    }
}

/// `CreateProcessW` includes the terminating NUL in its UTF-16 limit.
#[cfg(windows)]
const MAX_NOTIFY_COMMAND_LINE: usize = 32_767;
#[cfg(windows)]
const MAX_BATCH_COMMAND_LINE: usize = 8_191;

#[cfg(windows)]
fn windows_batch_target(program: &str) -> bool {
    // Windows strips trailing dots and spaces on ordinary paths.
    ["bat", "cmd"].into_iter().any(|batch| {
        std::path::Path::new(program.trim_end_matches(['.', ' ']))
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(batch))
    })
}

#[cfg(windows)]
fn windows_batch_invocation_prefix(argv: &[String]) -> anyhow::Result<usize> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    let (program, arguments) = argv.split_first().ok_or_else(|| anyhow::anyhow!("missing batch program"))?;
    let script = Path::new(program);
    let script_len = if script.file_name().is_some_and(|name| name == script.as_os_str()) {
        // The standard library resolves bare .cmd/.bat programs before invoking
        // cmd.exe. Budget the longest candidate rather than the short argv[0].
        let path = std::env::var_os("PATH");
        let current_exe = std::env::current_exe()?;
        let parent_len = path.as_deref().into_iter().flat_map(std::env::split_paths)
            .filter(|path| !path.as_os_str().is_empty())
            .map(|dir| std::path::absolute(dir).map(|p| p.as_os_str().encode_wide().count()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .chain(current_exe.parent().map(|p| p.as_os_str().encode_wide().count()))
            // Cover system directories not taken from PATH.
            .chain([260])
            .max()
            .unwrap_or(260);
        parent_len.saturating_add(1 + program.encode_utf16().count())
    } else {
        std::path::absolute(script)?.as_os_str().encode_wide().count()
    };
    // cmd.exe wrapper, program quotes, final wrapper quote, terminating NUL,
    // and the separator before the JSON argument.
    let prefix = "cmd.exe /e:ON /v:OFF /d /c \"".len().saturating_add(script_len + 5);
    arguments.iter().try_fold(prefix, |len, arg| {
        anyhow::ensure!(!arg.contains(['\r', '\n']), "Windows batch notify arguments cannot contain line breaks");
        // Allow an outer quote pair even when the native exe rules don't need
        // one; also allow for doubled trailing slashes and percent expansion
        // guards produced by std's batch encoder.
        let trailing = arg.as_bytes().iter().rev().take_while(|byte| **byte == b'\\').count();
        let percent = arg.bytes().filter(|byte| *byte == b'%').count();
        Ok(len.saturating_add(windows_argument_len(arg))
            .saturating_add(3 + trailing)
            .saturating_add(percent.saturating_mul(7)))
    })
}

/// Length after `std::process::Command` escapes a regular Windows argument.
/// Unlike shell-command's renderer, std only surrounds empty arguments or
/// arguments containing spaces/tabs with quotes; internal quotes are always
/// escaped. Count UTF-16 units, including doubled backslashes before quotes.
#[cfg(windows)]
fn windows_argument_len(argument: &str) -> usize {
    let quoted = argument.is_empty() || argument.contains([' ', '\t']);
    let mut length = if quoted { 2 } else { 0 };
    let mut backslashes = 0;
    for unit in argument.encode_utf16() {
        length += 1;
        if unit == u16::from(b'\\') {
            backslashes += 1;
        } else {
            if unit == u16::from(b'"') {
                length += backslashes + 1;
            }
            backslashes = 0;
        }
    }
    length + if quoted { backslashes } else { 0 }
}

/// Native executable command line: argv[0] is always quoted by std, each
/// subsequent argument has a separating space, and the line ends in a NUL.
#[cfg(windows)]
fn windows_notify_command_line_len(argv: &[String], payload: &str) -> usize {
    let Some((program, arguments)) = argv.split_first() else {
        return usize::MAX;
    };
    arguments
        .iter()
        .fold(program.encode_utf16().count() + 3, |length, argument| {
            length.saturating_add(1 + windows_argument_len(argument))
        })
        .saturating_add(1 + windows_argument_len(payload))
}

/// `Config::notify` appends one JSON argument, not a path or stdin payload.
/// Keep Windows' bounded serialization and preserve the payload shape when
/// shortening messages.
fn legacy_notify_argument(payload: &HookPayload, argv: &[String]) -> anyhow::Result<String> {
    #[cfg(windows)]
    {
        truncated_notify_json(payload, argv)
    }
    #[cfg(not(windows))]
    {
        let _ = argv;
        Ok(legacy_notify_json(payload)?)
    }
}

#[cfg(windows)]
fn notify_fields_lower_bound(payload: &HookPayload, bytes_per_unit: usize, include_assistant: bool) -> usize {
    let HookEvent::AfterAgent { event } = &payload.hook_event;
    // A UTF-16 unit accounts for at most three UTF-8 bytes. JSON syntax and
    // escaping cannot make these borrowed fields smaller.
    let assistant = include_assistant.then_some(event.last_assistant_message.as_deref()).flatten();
    [event.turn_id.len(), payload.client.as_deref().map_or(0, str::len), assistant.map_or(0, str::len)]
        .into_iter()
        .chain(event.input_messages.iter().map(String::len))
        .fold(0, |sum: usize, len| sum.saturating_add(len.div_ceil(bytes_per_unit)))
}

/// Count std's Windows argument escaping while serde emits JSON. UTF-8 lead
/// bytes determine UTF-16 width, so serializer writes may split a code point.
/// Retained JSON stops at the native argument budget. Serde may still scan a
/// borrowed string before writing its first span; no full encoded copy is kept.
#[cfg(windows)]
#[derive(Clone)]
struct NotifyArgumentWriter {
    bytes: Vec<u8>,
    length: usize,
    backslashes: usize,
    quoted: bool,
    batch: bool,
    limit: usize,
    exceeded: bool,
}

#[cfg(windows)]
impl NotifyArgumentWriter {
    fn new(limit: usize, batch: bool) -> Self {
        Self {
            bytes: Vec::new(),
            length: 0,
            backslashes: 0,
            quoted: batch, // A JSON object uses characters that force batch quotes.
            batch,
            limit,
            exceeded: false,
        }
    }

    fn append_json(&mut self, value: &impl Serialize) -> anyhow::Result<bool> {
        let result = serde_json::to_writer(&mut *self, value);
        if self.exceeded {
            return Ok(false);
        }
        result?;
        Ok(true)
    }

    fn with_message(&self, message: Option<&str>) -> anyhow::Result<Option<String>> {
        use std::io::Write;
        let mut candidate = self.clone();
        if !candidate.append_json(&message)? {
            return Ok(None);
        }
        let closing = candidate.write_all(b"}");
        if candidate.exceeded {
            return Ok(None);
        }
        closing?;
        Ok(Some(String::from_utf8(candidate.bytes)?))
    }
}

#[cfg(windows)]
impl std::io::Write for NotifyArgumentWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for &byte in bytes {
            if byte.is_ascii() {
                self.length += 1;
                if byte == b'\\' {
                    self.backslashes += 1;
                } else {
                    if byte == b'"' {
                        self.length += self.backslashes + 1;
                    } else if self.batch && byte == b'%' {
                        self.length += 7; // std protects literal percent characters.
                    }
                    self.backslashes = 0;
                }
                self.quoted |= matches!(byte, b' ' | b'\t');
            } else if byte >= 0xc0 {
                self.length += if byte >= 0xf0 { 2 } else { 1 };
                self.backslashes = 0;
            }
            // Complete JSON ends in `}`, so trailing argument backslashes
            // cannot occur. Do not charge a temporary backslash suffix twice.
            if self.length + (if self.quoted { 2 } else { 0 }) > self.limit {
                self.exceeded = true;
                return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "notification argument budget exceeded"));
            }
            self.bytes.push(byte);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// Re-serialize with `last_assistant_message` truncated to fit the command line.
///
/// Preserve user input and metadata. If even a null assistant message cannot
/// fit, report the failure instead of spawning with an oversized/missing event.
#[cfg(windows)]
fn truncated_notify_json(payload: &HookPayload, argv: &[String]) -> anyhow::Result<String> {
    use std::io::Write;
    let HookEvent::AfterAgent { event } = &payload.hook_event;
    let batch = argv.first().is_some_and(|program| windows_batch_target(program));
    let (command_limit, prefix_length) = if batch {
        (MAX_BATCH_COMMAND_LINE, windows_batch_invocation_prefix(argv)?)
    } else {
        // Subtract only the empty payload's quote pair, keeping its separator.
        (MAX_NOTIFY_COMMAND_LINE, windows_notify_command_line_len(argv, "").saturating_sub(2))
    };
    let oversized = || anyhow::anyhow!(
        "legacy notify command exceeds the Windows command-line limit of {command_limit} UTF-16 units even without the assistant message; shorten notify arguments or non-assistant notification fields"
    );
    let limit = command_limit.checked_sub(prefix_length).ok_or_else(oversized)?;
    if notify_fields_lower_bound(payload, 3, false) > limit {
        return Err(oversized());
    }
    let mut envelope = NotifyArgumentWriter::new(limit + 5, batch);
    if !envelope.append_json(&legacy_notification(payload, None))? {
        return Err(oversized());
    }
    let envelope = String::from_utf8(envelope.bytes)?;
    let prefix = envelope.strip_suffix("null}")
        .ok_or_else(|| anyhow::anyhow!("legacy notification assistant field is not terminal"))?;
    let mut writer = NotifyArgumentWriter::new(limit, batch);
    if writer.write_all(prefix.as_bytes()).is_err() {
        return Err(oversized());
    }
    // Every UTF-8 string needs at least one UTF-16 unit per three bytes,
    // before JSON/argv escaping. Skip provably excluded full-message scans.
    let original = event.last_assistant_message.as_deref();
    if original.is_none_or(|message| message.len() <= limit * 3)
        && let Some(complete) = writer.with_message(original)?
    {
        return Ok(complete);
    }
    // A present empty string can be shorter than null, so try the original
    // message before deciding that the invariant envelope cannot fit.
    let envelope = writer.with_message(None)?.ok_or_else(oversized)?;
    if let Some(message) = event.last_assistant_message.as_deref() {
        // Geometric reduction bounds retries. Check the serialized and escaped
        // result each time: both JSON escaping and the truncation marker cost
        // space, so a raw-byte estimate is not a sufficient stopping condition.
        let mut retained_bytes = (message.len() / 2).min(command_limit);
        loop {
            let shortened = codex_utils_string::truncate_middle_chars(message, retained_bytes);
            if let Some(candidate) = writer.with_message(Some(&shortened))? {
                return Ok(candidate);
            }
            if retained_bytes == 0 {
                break;
            }
            retained_bytes /= 2;
        }
    }
    Ok(envelope)
}

pub fn notify_hook(argv: Vec<String>) -> Hook {
    let argv = Arc::new(argv);
    Hook {
        name: "legacy_notify".to_string(),
        func: Arc::new(move |payload: &HookPayload| {
            let argv = Arc::clone(&argv);
            Box::pin(async move {
                let mut command = match command_from_argv(&argv) {
                    Some(command) => command,
                    None => return HookResult::Success,
                };
                let notify_payload = match legacy_notify_argument(payload, &argv) {
                    Ok(notify_payload) => notify_payload,
                    Err(err) => return HookResult::FailedContinue(err.into()),
                };
                command.arg(notify_payload);

                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());

                crate::mark_command_effects_possible();
                match command.spawn() {
                    Ok(_) => HookResult::Success,
                    Err(err) => HookResult::FailedContinue(err.into()),
                }
            })
        }),
    }
}

pub fn mutating_finalizer_hook(argv: Vec<String>) -> Hook {
    let argv = Arc::new(argv);
    Hook {
        name: "legacy_notify".to_string(),
        func: Arc::new(move |payload: &HookPayload| {
            let argv = Arc::clone(&argv);
            Box::pin(async move {
                let mut command = match command_from_argv(&argv) {
                    Some(command) => command,
                    None => return HookResult::Success,
                };
                let notify_payload = match legacy_notify_argument(payload, &argv) {
                    Ok(notify_payload) => notify_payload,
                    Err(err) => return HookResult::FailedAbort(err.into()),
                };
                command.arg(notify_payload);

                command.current_dir(payload.cwd.as_path());
                let result =
                    crate::engine::command_runner::run_finalizer_command(command, 600).await;
                match (result.exit_code, result.error) {
                    (Some(0), None) => HookResult::Success,
                    (exit_code, error) => HookResult::FailedAbort(
                        std::io::Error::other(error.unwrap_or_else(|| {
                            format!("mutating finalizer exited with code {exit_code:?}")
                        }))
                        .into(),
                    ),
                }
            })
        }),
    }
}

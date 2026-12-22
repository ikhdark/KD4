//! Local process inventory without a shell. Recorded sessions spent 156
//! `Get-CimInstance Win32_Process` pipelines in 2.5 days on one question:
//! which cargo/rustc/python processes are running, with which command line.
//! A Toolhelp snapshot supplies ids, parents and image names; limited-
//! information handles add path, start/CPU times, working set and, on
//! request, the command line. Read-only: no process is signaled.
use std::collections::BTreeMap;

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) struct ListProcessesHandler;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;
const MAX_FILTER_ITEMS: usize = 64;
const MAX_COMMAND_LINE_CHARS: usize = 4_096;
const MAX_MATCH_EXCERPT_CHARS: usize = 256;
const CANCELLED: &str = "process listing cancelled";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    pids: Vec<u32>,
    parent_pid: Option<u32>,
    command_line_regex: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_bool")]
    include_command_line: Option<bool>,
    after_pid: Option<u32>,
    limit: Option<usize>,
}

fn deserialize_present_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

struct Filter {
    names: Vec<ProcessNamePattern>,
    pids: Vec<u32>,
    parent_pid: Option<u32>,
    command_line: Option<regex::Regex>,
    include_command_line: bool,
    after_pid: Option<u32>,
    limit: usize,
}

impl ToolExecutor<ToolInvocation> for ListProcessesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("list_processes")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let strings = |description: &str| JsonSchema::array(
            JsonSchema::string(None),
            Some(description.into()),
        );
        ToolSpec::Function(ResponsesApiTool {
            name: "list_processes".into(),
            description: "List processes on this local Windows host without starting a shell: a Toolhelp snapshot plus limited-information process handles. Filters combine with AND; entries within names or pids combine with OR. Command lines are read only for command_line_regex or include_command_line. Protected, exited or identity-unverified processes can lack path, times, memory or command line; they are counted, and with command_line_regex they cannot match, so absence among them is unknown. Point-in-time and read-only: processes can exit and ids be reused afterwards, parent_pid may name an exited or reused process, and nothing is signaled or stopped. after_pid takes a fresh live snapshot with no guarantee against changes or PID reuse across pages. For an oversized direct result, use read_tool_output with the returned recovery arguments to recover that exact captured page instead.".into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("names".into(), strings("Image names, case-insensitive; .exe is optional and * matches any run (python, rustc.exe, cargo-*). At most 64.")),
                ("pids".into(), JsonSchema::array(JsonSchema::integer(None), Some("Process ids. At most 64.".into()))),
                ("parent_pid".into(), JsonSchema::integer(Some("Only direct children of this process id.".into()))),
                ("command_line_regex".into(), JsonSchema::string(Some("Case-insensitive Rust regex searched in each command line (cargo|rustc).".into()))),
                ("include_command_line".into(), JsonSchema::boolean(Some("Return a prefix of up to 4096 characters per command line and a bounded excerpt if the first regex match extends outside that prefix. Explicit false suppresses all command-line text even when filtering; omission defaults to true with a regex and false otherwise.".into()))),
                ("after_pid".into(), JsonSchema {
                    minimum: Some(0.into()),
                    maximum: Some(u32::MAX.into()),
                    ..JsonSchema::integer(Some("Only PIDs strictly above this value. For a fresh live page, pass next_after_pid with the same filters; this never resumes the original snapshot and can miss changes or reused PIDs.".into()))
                }),
                ("limit".into(), JsonSchema::integer(Some("Maximum processes returned, ordered by pid; default 100, at most 500. matched counts all matches above after_pid in this observation.".into()))),
            ]), None, Some(false.into())),
            output_schema: Some(crate::tools::context::exact_or_retained_output_schema(json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "observed_at":{"type":"string"}, "current_process_id":{"type":"integer"},
                    "matched":{"type":"integer","minimum":0,"description":"All matching processes in this snapshot after applying after_pid, if supplied."},
                    "truncated":{"type":"boolean"},
                    "next_after_pid":{"type":"integer","description":"Present when more processes matched. This is a lower PID bound for a fresh live snapshot, not a captured-result cursor."},
                    "details_unavailable":{"type":"integer","minimum":0, "description":"Returned processes whose path, times or memory could not be read."},
                    "command_line_unavailable":{"type":"integer","minimum":0, "description":"Processes whose command line could not be read: all passing name/pid/parent/after_pid filters when command_line_regex is set, otherwise only returned processes when command-line output is requested. Never matched by command_line_regex."},
                    "processes":{"type":"array","items":{"type":"object","additionalProperties":false,
                        "properties":{
                            "pid":{"type":"integer"}, "parent_pid":{"type":"integer"}, "name":{"type":"string"},
                            "threads":{"type":"integer"}, "path":{"type":["string","null"]},
                            "started_at":{"type":["string","null"]}, "cpu_seconds":{"type":["number","null"]},
                            "working_set_bytes":{"type":["integer","null"]},
                            "command_line":{"type":["string","null"]}, "command_line_truncated":{"const":true},
                            "command_line_match_excerpt":{"type":"object","additionalProperties":false,
                                "description":"Excerpt at the first regex match's undisplayed portion, capped at 256 characters. Offsets are zero-based UTF-8 bytes of the observed command-line text; the full match may extend outside the excerpt.",
                                "properties":{"start_byte":{"type":"integer"},"text":{"type":"string"},
                                    "match_start_byte":{"type":"integer"},"match_end_byte_exclusive":{"type":"integer"}},
                                "required":["start_byte","text","match_start_byte","match_end_byte_exclusive"]}
                        },
                        "required":["pid","parent_pid","name","threads","path","started_at","cpu_seconds","working_set_bytes"]}}
                },
                "required":["observed_at","current_process_id","matched","truncated","details_unavailable","command_line_unavailable","processes"]
            })).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let listed = async move {
            let refuse = |message: String| {
                FunctionCallError::structured(ToolFailure::handler_refusal(
                    ToolFailureCode::InvalidInput, message, "list_processes_arguments",
                ))
            };
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(refuse("list_processes requires function arguments".into()));
            };
            let args: Arguments = parse_arguments(arguments)?;
            // Registration requires the same local readiness and read-access gate.
            let access_message = "list_processes requires a local environment with full disk read access";
            if invocation.step_context.environments.primary().is_none() {
                return Err(FunctionCallError::structured(ToolFailure::no_effects(
                    ToolFailureCode::Failed, access_message,
                )));
            }
            if !invocation.step_context.turn.file_system_sandbox_policy().has_full_disk_read_access() {
                return Err(FunctionCallError::permission_denied_before_execution(
                    access_message, "filesystem_policy", "list_processes",
                ));
            }
            if args.names.len() > MAX_FILTER_ITEMS || args.pids.len() > MAX_FILTER_ITEMS {
                return Err(refuse(format!(
                    "list_processes accepts at most {MAX_FILTER_ITEMS} names and {MAX_FILTER_ITEMS} pids"
                )));
            }
            let command_line = args
                .command_line_regex
                .as_deref()
                .map(|pattern| {
                    regex::RegexBuilder::new(pattern)
                        .case_insensitive(true)
                        .size_limit(1 << 20)
                        .build()
                        .map_err(|error| refuse(format!("invalid command_line_regex: {error}. Use a case-insensitive Rust regex (1 MiB compile limit; no lookaround or backreferences), or filter by names or pids.")))
                })
                .transpose()?;
            let include_command_line = args.include_command_line.unwrap_or(command_line.is_some());
            let filter = Filter {
                names: args.names.iter().map(|name| ProcessNamePattern::new(name)).collect(),
                pids: args.pids,
                parent_pid: args.parent_pid,
                command_line,
                include_command_line,
                after_pid: args.after_pid,
                limit: args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
            };
            let cancellation = invocation.cancellation_token.child_token();
            let _cancel_on_drop = cancellation.clone().drop_guard();
            let cancelled = || FunctionCallError::structured(
                ToolFailure::no_effects(ToolFailureCode::Cancelled, CANCELLED).with_completed_execution(),
            );
            let value = tokio::select! {
                biased;
                _ = invocation.cancellation_token.cancelled() => return Err(cancelled()),
                result = tokio::task::spawn_blocking(move || list(&filter, &cancellation)) => result
                    .map_err(|error| FunctionCallError::RespondToModel(format!("process listing worker failed: {error}")))?
                    .map_err(|message| if message == CANCELLED {
                        cancelled()
                    } else {
                        FunctionCallError::RespondToModel(message)
                    })?,
            };
            crate::tools::context::deliver_exact_or_retain(JsonToolOutput::new(value), &invocation).await
        };
        // A Toolhelp snapshot and limited-query handles only observe processes;
        // a legacy failure leaves no effects to recover.
        Box::pin(async move {
            listed
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for ListProcessesHandler {
    fn is_workspace_independent(&self) -> bool {
        // Observing a running producer must not wait for its workspace lease.
        // Environment and full-disk-read authorization remain in the handler.
        true
    }

    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

struct ProcessNamePattern {
    parts: Vec<String>,
}

impl ProcessNamePattern {
    fn new(pattern: &str) -> Self {
        Self { parts: pattern.to_lowercase().split('*').map(str::to_owned).collect() }
    }

    fn matches(&self, name: &str) -> bool {
        self.matches_full(name)
            || name.strip_suffix(".exe").is_some_and(|stem| self.matches_full(stem))
    }

    fn matches_full(&self, text: &str) -> bool {
        let [first, middle @ .., last] = self.parts.as_slice() else {
            return self.parts.first().is_some_and(|part| part == text);
        };
        let Some(mut rest) = text.strip_prefix(first) else { return false; };
        for part in middle {
            let Some(index) = rest.find(part) else { return false; };
            rest = &rest[index + part.len()..];
        }
        rest.ends_with(last)
    }
}

struct Entry {
    pid: u32,
    parent_pid: u32,
    name: String,
    threads: u32,
}

#[derive(Default)]
struct Details {
    path: Option<String>,
    started_at: Option<String>,
    cpu_seconds: Option<f64>,
    working_set_bytes: Option<u64>,
}

fn check_cancelled(cancellation: &CancellationToken) -> Result<(), String> {
    if cancellation.is_cancelled() {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

fn command_line_preview(
    process: &mut serde_json::Value,
    line: Option<String>,
    regex: Option<&regex::Regex>,
) {
    let Some(mut line) = line else {
        process["command_line"] = serde_json::Value::Null;
        return;
    };
    if let Some((prefix_end, _)) = line.char_indices().nth(MAX_COMMAND_LINE_CHARS) {
        process["command_line_truncated"] = true.into();
        if let Some(matched) = regex.and_then(|regex| regex.find(&line))
            && (matched.end() > prefix_end || matched.start() >= prefix_end)
        {
            let start = matched.start().max(prefix_end);
            let text = &line[start..];
            let end = text
                .char_indices()
                .nth(MAX_MATCH_EXCERPT_CHARS)
                .map_or(text.len(), |(end, _)| end);
            process["command_line_match_excerpt"] = json!({
                "start_byte": start,
                "text": &text[..end],
                "match_start_byte": matched.start(),
                "match_end_byte_exclusive": matched.end(),
            });
        }
        line.truncate(prefix_end);
    }
    process["command_line"] = json!(line);
}

fn matching_entries(filter: &Filter, cancellation: &CancellationToken) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for entry in platform::snapshot(cancellation)? {
        check_cancelled(cancellation)?;
        if filter.after_pid.is_some_and(|after| entry.pid <= after)
            || (!filter.pids.is_empty() && !filter.pids.contains(&entry.pid))
            || filter.parent_pid.is_some_and(|parent| entry.parent_pid != parent)
        {
            continue;
        }
        if !filter.names.is_empty() {
            let name = entry.name.to_lowercase();
            if !filter.names.iter().any(|pattern| pattern.matches(&name)) {
                continue;
            }
        }
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.pid);
    Ok(entries)
}

fn list(filter: &Filter, cancellation: &CancellationToken) -> Result<serde_json::Value, String> {
    let candidates = matching_entries(filter, cancellation)?;
    let take = if filter.command_line.is_some() { candidates.len() } else { filter.limit };
    let mut handles = BTreeMap::new();
    // Open candidate handles before the authoritative snapshot. A process
    // still alive after that snapshot has held its unique PID across capture,
    // making the join independent of clock changes and executable name reuse.
    for entry in candidates.into_iter().take(take) {
        check_cancelled(cancellation)?;
        if let Some(process) = platform::Process::open(entry.pid) {
            handles.insert(entry.pid, process);
        }
    }
    let observed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let entries = matching_entries(filter, cancellation)?;
    let mut path_buffer = Vec::new();
    let read_command_line = filter.include_command_line || filter.command_line.is_some();
    let mut matched = 0usize;
    let mut details_unavailable = 0usize;
    let mut command_line_unavailable = 0usize;
    let mut processes = Vec::new();
    let mut last_returned_pid = None;
    for entry in entries {
        check_cancelled(cancellation)?;
        if processes.len() >= filter.limit && filter.command_line.is_none() {
            matched += 1;
            continue;
        }
        let handle = handles.remove(&entry.pid).filter(platform::Process::is_running);
        check_cancelled(cancellation)?;
        let command_line = if read_command_line {
            let line = handle.as_ref().and_then(|process| process.command_line(cancellation));
            check_cancelled(cancellation)?;
            if line.is_none() {
                command_line_unavailable += 1;
            }
            line
        } else {
            None
        };
        if let Some(regex) = &filter.command_line
            && !command_line.as_deref().is_some_and(|line| regex.is_match(line))
        {
            continue;
        }
        matched += 1;
        if processes.len() >= filter.limit {
            continue;
        }
        let details = match handle {
            Some(process) => process.details(cancellation, &mut path_buffer)?,
            None => Details::default(),
        };
        if details.path.is_none()
            || details.started_at.is_none()
            || details.cpu_seconds.is_none()
            || details.working_set_bytes.is_none()
        {
            details_unavailable += 1;
        }
        let mut process = json!({
            "pid":entry.pid, "parent_pid":entry.parent_pid, "name":entry.name,
            "threads":entry.threads, "path":details.path, "started_at":details.started_at,
            "cpu_seconds":details.cpu_seconds, "working_set_bytes":details.working_set_bytes,
        });
        if filter.include_command_line {
            command_line_preview(&mut process, command_line, filter.command_line.as_ref());
        }
        last_returned_pid = Some(entry.pid);
        processes.push(process);
    }
    check_cancelled(cancellation)?;
    let truncated = matched > processes.len();
    let mut value = json!({
        "observed_at":observed_at, "current_process_id":std::process::id(),
        "matched":matched, "truncated":truncated,
        "details_unavailable":details_unavailable, "command_line_unavailable":command_line_unavailable,
        "processes":processes,
    });
    if truncated && let Some(pid) = last_returned_pid {
        value["next_after_pid"] = json!(pid);
    }
    Ok(value)
}

#[cfg(windows)]
mod platform {
    use tokio_util::sync::CancellationToken;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::CreateToolhelp32Snapshot;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32FirstW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::Process32NextW;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::TH32CS_SNAPPROCESS;
    use windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
    use windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    use windows_sys::Win32::System::Threading::OpenProcess;
    use windows_sys::Win32::System::Threading::PROCESS_NAME_WIN32;
    use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    use windows_sys::Win32::System::Threading::PROCESS_SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    use super::Details;
    use super::Entry;
    use super::check_cancelled;

    // ProcessCommandLineInformation (Windows 8.1+) needs only a limited-
    // information handle, unlike reading another process's PEB. Declared
    // here so the build does not need a new windows-sys feature.
    const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtQueryInformationProcess(
            process: HANDLE,
            class: i32,
            information: *mut core::ffi::c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned open by a successful Win32 call
            // and is closed exactly once here.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn snapshot(cancellation: &CancellationToken) -> Result<Vec<Entry>, String> {
        check_cancelled(cancellation)?;
        // SAFETY: plain Win32 call; the result is checked before use.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return Err(format!("process snapshot failed: {}", std::io::Error::last_os_error()));
        }
        let snapshot = Handle(snapshot);
        // SAFETY: PROCESSENTRY32W is plain data; dwSize is set as required.
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut entries = Vec::new();
        // SAFETY: the snapshot handle is open and `entry` is initialized.
        let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while more {
            check_cancelled(cancellation)?;
            let length = entry.szExeFile.iter().position(|&unit| unit == 0).unwrap_or(entry.szExeFile.len());
            entries.push(Entry {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..length]),
                threads: entry.cntThreads,
            });
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        // FALSE is not necessarily EOF. Do not return a partial inventory as
        // complete if the native enumerator failed after yielding entries.
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES as i32) {
            return Err(format!("process snapshot enumeration failed: {error}"));
        }
        if entries.is_empty() {
            return Err(format!("process snapshot was empty: {}", std::io::Error::last_os_error()));
        }
        Ok(entries)
    }

    pub(super) struct Process {
        handle: Handle,
    }

    impl Process {
        pub(super) fn open(pid: u32) -> Option<Self> {
            // SAFETY: plain Win32 call; a null handle means no access.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                None
            } else {
                Some(Self { handle: Handle(handle) })
            }
        }

        pub(super) fn is_running(&self) -> bool {
            // SAFETY: the handle is valid and includes SYNCHRONIZE; zero does not block.
            (unsafe { WaitForSingleObject(self.handle.0, 0) }) == WAIT_TIMEOUT
        }

        pub(super) fn command_line(&self, cancellation: &CancellationToken) -> Option<String> {
            query_command_line(self.handle.0, cancellation)
        }

        pub(super) fn details(
            &self,
            cancellation: &CancellationToken,
            path: &mut Vec<u16>,
        ) -> Result<Details, String> {
            check_cancelled(cancellation)?;
            let handle = &self.handle;
            let mut details = Details::default();
            path.resize(32_768, 0);
            let mut size = path.len() as u32;
            // SAFETY: the buffer holds `size` UTF-16 units.
            if unsafe { QueryFullProcessImageNameW(handle.0, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut size) } != 0 {
                details.path = Some(String::from_utf16_lossy(&path[..size as usize]));
            }
            check_cancelled(cancellation)?;
            let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: four valid FILETIME out-pointers.
            if unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) } != 0 {
                let ticks = |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
                // FILETIME counts 100 ns intervals from 1601-01-01.
                let unix_ms = (ticks(created) as i64 - 116_444_736_000_000_000) / 10_000;
                details.started_at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(unix_ms)
                    .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                details.cpu_seconds = Some((ticks(kernel) + ticks(user)) as f64 / 10_000_000.0);
            }
            check_cancelled(cancellation)?;
            // SAFETY: PROCESS_MEMORY_COUNTERS is plain data with its size passed.
            let mut memory: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
            let memory_size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if unsafe { K32GetProcessMemoryInfo(handle.0, &mut memory, memory_size) } != 0 {
                details.working_set_bytes = Some(memory.WorkingSetSize as u64);
            }
            Ok(details)
        }
    }

    fn query_command_line(handle: HANDLE, cancellation: &CancellationToken) -> Option<String> {
        if cancellation.is_cancelled() {
            return None;
        }
        let mut length = 0u32;
        // SAFETY: a zero-length query only reports the required size.
        unsafe {
            NtQueryInformationProcess(handle, PROCESS_COMMAND_LINE_INFORMATION, std::ptr::null_mut(), 0, &mut length)
        };
        let needed = (length as usize).max(std::mem::size_of::<UNICODE_STRING>());
        if cancellation.is_cancelled() || needed > 1 << 20 {
            return None;
        }
        // u64 storage keeps the UNICODE_STRING header aligned.
        let mut buffer = vec![0u64; needed.div_ceil(8)];
        // SAFETY: the buffer holds `needed` bytes; on success it starts with a
        // UNICODE_STRING whose Buffer points into this allocation.
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                PROCESS_COMMAND_LINE_INFORMATION,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut length,
            )
        };
        if status < 0 {
            return None;
        }
        // SAFETY: success guarantees the header; Length is in bytes.
        let text = unsafe {
            let header = &*buffer.as_ptr().cast::<UNICODE_STRING>();
            if header.Buffer.is_null() || header.Length == 0 {
                return Some(String::new());
            }
            let start = header.Buffer as usize;
            let base = buffer.as_ptr() as usize;
            let end = start.checked_add(usize::from(header.Length))?;
            if start < base || end > base + buffer.len() * 8 {
                return None;
            }
            std::slice::from_raw_parts(header.Buffer, usize::from(header.Length) / 2)
        };
        Some(String::from_utf16_lossy(text))
    }
}

#[cfg(not(windows))]
mod platform {
    use tokio_util::sync::CancellationToken;

    use super::Details;
    use super::Entry;

    pub(super) fn snapshot(_cancellation: &CancellationToken) -> Result<Vec<Entry>, String> {
        Err("list_processes is only available on Windows".into())
    }

    pub(super) struct Process;

    impl Process {
        pub(super) fn open(_pid: u32) -> Option<Self> {
            None
        }

        pub(super) fn is_running(&self) -> bool {
            false
        }

        pub(super) fn command_line(&self, _cancellation: &CancellationToken) -> Option<String> {
            None
        }

        pub(super) fn details(
            &self,
            _cancellation: &CancellationToken,
            _path: &mut Vec<u16>,
        ) -> Result<Details, String> {
            Ok(Details::default())
        }
    }
}

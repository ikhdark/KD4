//! Bounded access to the cached PowerShell parser.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::time::Duration;
use std::time::Instant;

use crate::script_commands::LastPipeline;
use crate::script_commands::ScriptCommands;
use crate::script_commands::Statement;
use crate::shell_detect::installed_pwsh_path;
use crate::shell_detect::is_pwsh_executable;
use process::PowershellParserProcess;
use process::with_cached_process;
pub use syntax_error::powershell_brace_lists;
pub use syntax_error::powershell_command_syntax_error;
pub(crate) use trusted_host::is_trusted_powershell_host;
pub(crate) use trusted_host::trusted_powershell_host_path;
use blocking_work::BLOCKING_PARSER_WORK;
use trusted_host::requested_executable_matches_trusted;
use trusted_host::windows_path_is_remote_or_device;

mod process;

const POWERSHELL_PARSER_SCRIPT: &str = include_str!("powershell_parser.ps1");
mod windows_process;
mod blocking_work;
mod syntax_error;
mod trusted_host;

// Each phase has its own admission/response budget. Blocking filesystem and
// process launch syscalls may outlive their caller, but occupy a bounded lane
// until they complete; a late result is never used by the expired request.
const POWERSHELL_PARSER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SCOPED_SYNTAX_BYTES: usize = 512 * 1024;
const MAX_CACHED_SYNTAX_ENTRIES: usize = 32;
// Bound the source before allocating UTF-16/base64, then bound both JSON frames
// (excluding LF) on the wire. powershell_parser.ps1 enforces the same frame cap.
const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_FRAME_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct ScopedSyntaxEntries {
    entries: Vec<(PathBuf, String, Arc<ScopedSyntax>)>,
    retained_bytes: usize,
}

/// Invocation-local syntax evidence. Never use this to cache executable
/// resolution: cwd, PATH, PATHEXT and filesystem state remain live inputs.
#[derive(Clone, Default)]
pub struct PowershellAnalysisScope {
    entries: Arc<Mutex<ScopedSyntaxEntries>>,
    executable: Arc<std::sync::OnceLock<String>>,
}

#[derive(Default)]
struct ScopedSyntax {
    outcome: Mutex<Option<PowershellParseOutcome>>,
    completed: Condvar,
}

tokio::task_local! {
    static ACTIVE_ANALYSIS: PowershellAnalysisScope;
}
thread_local! {
    static BLOCKING_ANALYSIS: std::cell::RefCell<Option<PowershellAnalysisScope>> = const { std::cell::RefCell::new(None) };
}

impl PowershellAnalysisScope {
    /// Bind workload-only classification to this invocation's selected host.
    /// Explicit nested shell wrappers continue to carry their own executable.
    pub fn select_executable(executable: String) {
        if let Some(scope) = Self::current() {
            let _ = scope.executable.set(executable);
        }
    }

    pub fn selected_executable() -> String {
        Self::current()
            .and_then(|scope| scope.executable.get().cloned())
            .unwrap_or_else(|| "pwsh".into())
    }

    pub fn current() -> Option<Self> {
        ACTIVE_ANALYSIS.try_with(Clone::clone).ok()
            .or_else(|| BLOCKING_ANALYSIS.with(|slot| slot.borrow().clone()))
    }

    pub async fn scope<F: std::future::Future>(self, future: F) -> F::Output {
        ACTIVE_ANALYSIS.scope(self, future).await
    }

    pub fn scope_sync<T>(context: Option<Self>, operation: impl FnOnce() -> T) -> T {
        struct Restore(Option<PowershellAnalysisScope>);
        impl Drop for Restore {
            fn drop(&mut self) {
                BLOCKING_ANALYSIS.with(|slot| slot.replace(self.0.take()));
            }
        }
        let _restore = Restore(BLOCKING_ANALYSIS.with(|slot| slot.replace(context)));
        operation()
    }

    fn syntax_for(
        &self,
        host: &TrustedPowershellHost,
        script: &str,
        deadline: Instant,
    ) -> PowershellParseOutcome {
        let (entry, owner) = {
            let mut cache = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((_, _, entry)) = cache.entries.iter().find(|(path, source, _)| {
                path == &host.path && source == script
            }) {
                (Arc::clone(entry), false)
            } else {
                let size = host.path.as_os_str().len() + script.len()
                    + std::mem::size_of::<(PathBuf, String, Arc<ScopedSyntax>)>()
                    + std::mem::size_of::<ScopedSyntax>();
                if cache.entries.len() >= MAX_CACHED_SYNTAX_ENTRIES
                    || cache.retained_bytes + size > MAX_SCOPED_SYNTAX_BYTES
                {
                    return PowershellParseOutcome::Failed;
                }
                let entry = Arc::new(ScopedSyntax::default());
                cache.retained_bytes += size;
                cache.entries.push((host.path.clone(), script.to_owned(), Arc::clone(&entry)));
                (entry, true)
            }
        };

        if owner {
            // Only the owner starts work; waiters have independent deadlines.
            let mut outcome = parse_syntax_before(host, script, deadline);
            let mut cache = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let size = outcome.retained_bytes();
            if cache.retained_bytes + size > MAX_SCOPED_SYNTAX_BYTES {
                // Keep a bounded fail-closed entry instead of repeating the work.
                outcome = PowershellParseOutcome::Failed;
            } else {
                cache.retained_bytes += size;
            }
            *entry.outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome.clone());
            entry.completed.notify_all();
            outcome
        } else {
            let mut outcome = entry.outcome.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(outcome) = outcome.as_ref() {
                    return outcome.clone();
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return PowershellParseOutcome::Failed;
                };
                outcome = entry.completed.wait_timeout(outcome, remaining)
                    .unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }
}

struct TrustedPowershellHost {
    path: PathBuf,
}

type CachedParser = Mutex<Option<PowershellParserProcess>>;
const MAX_SPARE_PARSERS: usize = 4;
static SPARE_PARSERS: LazyLock<[CachedParser; MAX_SPARE_PARSERS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(None)));
static PARSER_PROCESS: CachedParser = Mutex::new(None);
static PARSER_AVAILABILITY: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

fn notify_parser_available() {
    let _guard = PARSER_AVAILABILITY
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    PARSER_AVAILABILITY.1.notify_all();
}

fn wait_for_cached_parser<'a>(
    parser: &'a CachedParser,
    spare_parsers: &'a [CachedParser],
    deadline: Instant,
) -> Option<CachedParserAccess<'a>> {
    let mut available = PARSER_AVAILABILITY
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        match acquire_cached_parser(parser, spare_parsers) {
            CachedParserAccess::Saturated => {}
            parser => return Some(parser),
        }
        available = PARSER_AVAILABILITY
            .1
            .wait_timeout(available, remaining)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

fn discover_host_before(
    executable: &str,
    deadline: Instant,
    verify_final_host: impl FnOnce(&Path) -> bool + Send + 'static,
) -> Option<TrustedPowershellHost> {
    if executable.len() > MAX_SOURCE_BYTES
        || !is_pwsh_executable(executable)
        || windows_path_is_remote_or_device(Path::new(executable))
    {
        return None;
    }
    let requested = executable.to_owned();
    BLOCKING_PARSER_WORK.run(deadline, move || {
        let path = installed_pwsh_path().ok()?;
        // A syntax certificate from a different PowerShell installation
        // cannot prove the requested host. Keep both checks operation-local.
        (requested_executable_matches_trusted(&requested, &path) && verify_final_host(&path))
            .then_some(TrustedPowershellHost { path })
    })?
}

/// Warm the same trusted host used by command analysis. Speculation never
/// waits for an occupied parser or consumes the spare foreground parser.
pub fn prewarm_powershell_parser(executable: &str) {
    let deadline = Instant::now() + POWERSHELL_PARSER_TIMEOUT;
    if let Ok(mut parser) = PARSER_PROCESS.try_lock()
        && parser.is_none()
        && let Some(host) = discover_host_before(executable, deadline, |_| true)
    {
        let _ = with_cached_process(&mut parser, &host, deadline, |process, deadline| {
            process.parse_syntax_before("", deadline)
        });
    }
    notify_parser_available();
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PowershellResolutionState {
    pub cwd: String,
    pub path: String,
    pub pathext: String,
}

impl PowershellResolutionState {
    pub(crate) fn inputs_fit(bytes: usize) -> bool {
        bytes <= MAX_FRAME_BYTES
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PowershellInvocation<'a> {
    InlineCommand { script: &'a str, no_profile: bool },
    Opaque,
    Bare,
    Empty,
    Invalid,
}

impl<'a> PowershellInvocation<'a> {
    fn inline(script: &'a str, no_profile: bool) -> Self {
        // A lone dash reads source from stdin; it is not inline script text.
        if script == "-" {
            Self::Opaque
        } else {
            Self::InlineCommand { script, no_profile }
        }
    }
}

/// Parse the PowerShell host argument envelope once for every command-safety consumer.
///
/// Only `-Command` exposes source that can be inspected. File, encoded, bare, and unknown forms
/// remain opaque so callers cannot accidentally reinterpret them as inline script text.
pub(crate) fn parse_powershell_invocation(args: &[String]) -> PowershellInvocation<'_> {
    if args.is_empty() {
        return PowershellInvocation::Empty;
    }

    let mut idx = 0;
    let mut no_profile = false;
    while idx < args.len() {
        let arg = &args[idx];
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "-command" | "/command" | "-c" => {
                let Some(script) = args.get(idx + 1) else {
                    return PowershellInvocation::Invalid;
                };
                if idx + 2 != args.len() {
                    return PowershellInvocation::Invalid;
                }
                return PowershellInvocation::inline(script, no_profile);
            }
            _ if lower.starts_with("-command:") || lower.starts_with("/command:") => {
                if idx + 1 != args.len() {
                    return PowershellInvocation::Invalid;
                }
                let Some((_, script)) = arg.split_once(':') else {
                    return PowershellInvocation::Invalid;
                };
                return PowershellInvocation::inline(script, no_profile);
            }
            "-noprofile" => {
                no_profile = true;
                idx += 1;
            }
            "-nologo" | "-noninteractive" | "-mta" | "-sta" => {
                idx += 1;
            }
            "-encodedcommand" | "-ec" | "-file" | "/file" | "-windowstyle" | "-executionpolicy"
            | "-workingdirectory" => {
                return PowershellInvocation::Opaque;
            }
            _ if lower.starts_with('-') => return PowershellInvocation::Opaque,
            _ => return PowershellInvocation::Bare,
        }
    }

    PowershellInvocation::Empty
}

/// Use the bounded parser pool for the single supported PowerShell installation.
pub(super) fn parse_with_powershell_ast(executable: &str, script: &str) -> PowershellParseOutcome {
    let deadline = Instant::now() + POWERSHELL_PARSER_TIMEOUT;
    if script.len() > MAX_SOURCE_BYTES {
        return PowershellParseOutcome::Failed;
    }
    let Some(host) = discover_host_before(executable, deadline, |_| true) else {
        return PowershellParseOutcome::Failed;
    };
    syntax_for_host(&host, script, deadline)
}

fn syntax_for_host(
    host: &TrustedPowershellHost,
    script: &str,
    deadline: Instant,
) -> PowershellParseOutcome {
    if let Some(scope) = PowershellAnalysisScope::current() {
        scope.syntax_for(host, script, deadline)
    } else {
        parse_syntax_before(host, script, deadline)
    }
}

fn parse_syntax_before(
    host: &TrustedPowershellHost,
    script: &str,
    deadline: Instant,
) -> PowershellParseOutcome {
    with_parser_before(host, deadline, |process, deadline| {
        process.parse_syntax_before(script, deadline)
    }).unwrap_or(PowershellParseOutcome::Failed)
}

fn with_parser_before<T>(
    host: &TrustedPowershellHost,
    deadline: Instant,
    operation: impl FnMut(&mut PowershellParserProcess, Instant) -> std::io::Result<T>,
) -> Option<T> {
    if Instant::now() >= deadline {
        return None;
    }
    let access = match acquire_cached_parser(&PARSER_PROCESS, SPARE_PARSERS.as_slice()) {
        CachedParserAccess::Saturated => {
            wait_for_cached_parser(&PARSER_PROCESS, SPARE_PARSERS.as_slice(), deadline)
                .unwrap_or(CachedParserAccess::Saturated)
        }
        access => access,
    };
    let outcome = match access {
        CachedParserAccess::Shared(mut parser) => {
            with_cached_process(&mut parser, host, deadline, operation)
        }
        CachedParserAccess::Spare(mut parser) => {
            // Retain the overflow host and its syntax cache across bursts.
            with_cached_process(&mut parser, host, deadline, operation)
        }
        CachedParserAccess::Saturated => None,
    };
    notify_parser_available();
    outcome
}

enum CachedParserAccess<'a> {
    Shared(MutexGuard<'a, Option<PowershellParserProcess>>),
    Spare(MutexGuard<'a, Option<PowershellParserProcess>>),
    Saturated,
}

fn acquire_cached_parser<'a>(
    parser: &'a CachedParser,
    spare_parsers: &'a [CachedParser],
) -> CachedParserAccess<'a> {
    match parser.try_lock() {
        Ok(parser) => return CachedParserAccess::Shared(parser),
        Err(TryLockError::Poisoned(poisoned)) => {
            return CachedParserAccess::Shared(poisoned.into_inner());
        }
        Err(TryLockError::WouldBlock) => {}
    }
    for spare in spare_parsers {
        match spare.try_lock() {
            Ok(slot) => return CachedParserAccess::Spare(slot),
            Err(TryLockError::Poisoned(poisoned)) => {
                return CachedParserAccess::Spare(poisoned.into_inner());
            }
            Err(TryLockError::WouldBlock) => {}
        }
    }
    CachedParserAccess::Saturated
}

pub(crate) fn try_parse_powershell_ast_commands(
    executable: &str,
    script: &str,
) -> Option<Vec<Vec<String>>> {
    try_parse_powershell_ast_analysis(executable, script).map(|analysis| analysis.commands)
}

/// What a valid script starts, for recognition. Never use it for safety or direct execution.
pub(crate) fn powershell_script_commands(executable: &str, script: &str) -> Option<ScriptCommands> {
    match parse_with_powershell_ast(executable, script) {
        PowershellParseOutcome::Analysis(PowershellParseAnalysis { commands, statements, last_pipeline, .. }) => {
            Some(ScriptCommands { commands, statements, last_pipeline })
        }
        PowershellParseOutcome::Unsupported(script) => Some(script),
        PowershellParseOutcome::SyntaxError(_) | PowershellParseOutcome::Failed => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PowershellDirectArgvCandidate {
    pub argv: Vec<String>,
    pub native_argument_mode: String,
    pub powershell_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PowershellParseAnalysis {
    pub commands: Vec<Vec<String>>,
    pub statements: Vec<Statement>,
    pub last_pipeline: LastPipeline,
    pub direct_argv: Option<PowershellDirectArgvCandidate>,
    /// Resource inspection only; not a direct-execution or runner-receipt proof.
    pub inspection_argv: Option<Vec<String>>,
    pub resolved_application: Option<String>,
}

pub(crate) fn try_parse_powershell_ast_analysis(
    executable: &str,
    script: &str,
) -> Option<PowershellParseAnalysis> {
    match parse_with_powershell_ast(executable, script) {
        PowershellParseOutcome::Analysis(analysis) => Some(analysis),
        PowershellParseOutcome::Unsupported(_)
        | PowershellParseOutcome::Failed
        | PowershellParseOutcome::SyntaxError(_) => None,
    }
}

pub(crate) fn try_parse_powershell_ast_analysis_with_resolution(
    executable: &str,
    script: &str,
    resolution: Option<&PowershellResolutionState>,
    verify_final_host: impl FnOnce(&Path) -> bool + Send + 'static,
) -> Option<PowershellParseAnalysis> {
    if script.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let deadline = Instant::now() + POWERSHELL_PARSER_TIMEOUT;
    let host = discover_host_before(executable, deadline, verify_final_host)?;
    let PowershellParseOutcome::Analysis(mut analysis) = syntax_for_host(&host, script, deadline)
    else {
        return None;
    };
    if let (Some(state), Some(candidate)) = (resolution, analysis.direct_argv.as_ref()) {
        // A cached syntax certificate never owns the deadline (or the failure)
        // of a later, live lookup. Only its literal name and expected argument
        // semantics cross the wire, independently of the original script.
        let deadline = Instant::now() + POWERSHELL_PARSER_TIMEOUT;
        analysis.resolved_application = with_parser_before(&host, deadline, |process, deadline| {
            process.resolve_before(candidate, state, deadline)
        })?;
    }
    Some(analysis)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PowershellParseOutcome {
    Analysis(PowershellParseAnalysis),
    Unsupported(ScriptCommands),
    SyntaxError(String),
    Failed,
}

impl PowershellParseOutcome {
    fn retained_bytes(&self) -> usize {
        fn argv_size(argv: &Vec<String>) -> usize {
            argv.capacity() * std::mem::size_of::<String>()
                + argv.iter().map(String::capacity).sum::<usize>()
        }

        fn commands_size(commands: &Vec<Vec<String>>) -> usize {
            commands.capacity() * std::mem::size_of::<Vec<String>>()
                + commands.iter().map(argv_size).sum::<usize>()
        }
        fn pipeline_size(pipeline: &LastPipeline) -> usize {
            let commands = pipeline.commands.iter().map(|words| {
                std::mem::size_of::<Vec<Option<String>>>()
                    + words.capacity() * std::mem::size_of::<Option<String>>()
                    + words.iter().flatten().map(String::capacity).sum::<usize>()
            });
            commands.sum::<usize>() + argv_size(&pipeline.silenced)
        }
        match self {
            Self::Analysis(analysis) => {
                commands_size(&analysis.commands)
                    + pipeline_size(&analysis.last_pipeline)
                    + analysis.statements.capacity() * std::mem::size_of::<Statement>()
                    + analysis.inspection_argv.as_ref().map_or(0, argv_size)
                    + analysis.direct_argv.as_ref().map_or(0, |candidate| {
                        argv_size(&candidate.argv) + candidate.native_argument_mode.capacity()
                            + candidate.powershell_version.capacity()
                    })
                    + analysis.resolved_application.as_ref().map_or(0, String::capacity)
            }
            Self::Unsupported(script) => {
                commands_size(&script.commands)
                    + pipeline_size(&script.last_pipeline)
                    + script.statements.capacity() * std::mem::size_of::<Statement>()
            }
            Self::SyntaxError(diagnostic) => diagnostic.capacity(),
            Self::Failed => 0,
        }
    }
}

fn encode_powershell_base64(script: &str) -> String {
    let mut utf16 = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    BASE64_STANDARD.encode(utf16)
}

const PARSER_SOURCE_ENV: &str = "CODEX_INTERNAL_POWERSHELL_PARSER_SOURCE";
const PARSER_BOOTSTRAP: &str = concat!(
    "if ($PSVersionTable.PSVersion.Major -ne 7) { exit 1 }; ",
    "Invoke-Expression ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($env:",
    "CODEX_INTERNAL_POWERSHELL_PARSER_SOURCE",
    ")))"
);

fn encoded_parser_source() -> &'static str {
    static ENCODED: LazyLock<String> =
        LazyLock::new(|| BASE64_STANDARD.encode(POWERSHELL_PARSER_SCRIPT.as_bytes()));
    &ENCODED
}

fn encoded_parser_bootstrap() -> &'static str {
    static ENCODED: LazyLock<String> = LazyLock::new(|| encode_powershell_base64(PARSER_BOOTSTRAP));
    &ENCODED
}

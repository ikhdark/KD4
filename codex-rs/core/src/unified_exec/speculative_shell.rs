//! Speculative PowerShell 7 host for local, non-interactive `-Command` launches.
//!
//! Starting pwsh costs roughly 150 ms before a command runs. After an eligible
//! launch (and when a shell-capable call is announced), bootstrap hosts are
//! pre-started with the same executable, flags, working directory and environment.
//! When a later launch has the identical key, its exact `-Command` script is handed
//! to such a host over a private named pipe.
//!
//! The process command line still contains the bootstrap, not the requested script.
//! Only a bounded, self-contained literal or literal exit status is eligible (with
//! the exact KD4 launch wrappers). Any cmdlet, native child or dynamic script can
//! observe invocation state directly or indirectly and goes through the ordinary
//! launch. Warm startup is not transparent for general PowerShell programs.
//!
//! Spares live in one process-wide pool shared by all app-server threads. The two
//! slots can warm the same key for back-to-back launches or hold one host each for
//! two keys. `CODEX_THREAD_ID` is the only per-thread variable, so it
//! is excluded from the key and bound by the bootstrap at handoff, before caller code.
//!
//! A host is created like an ordinary launch, then lowered to below normal while
//! still suspended so its startup yields to demand work; the bootstrap restores the
//! class Windows assigned at creation before running caller code.
//!
//! The bootstrap (`speculative_shell_bootstrap.ps1`) always starts with `-NoProfile`,
//! so a discarded speculation never runs user profile code. For a login launch it
//! accepts only when every `$PROFILE` file is absent or empty, which makes skipping
//! profile loading equivalent. A non-empty profile temporarily suppresses new
//! login spares for that launch key. It accepts only scripts that parse and admit an
//! appended `$?` capture, dot-sources the script at global scope and leaves the exit
//! code to the host's `-Command` rule (`$?` of the last statement, or an explicit
//! `exit`). A key mismatch, decline, timeout, dead host or failure before commit
//! falls back to the ordinary launch. A ready host cannot run caller code until
//! committed; once commit is attempted, a failed handoff never retries cold.
//!
//! The script is written only after the pipe client is verified to be the host's
//! own process. An accepted host is attributed to the consuming call's process
//! observation scope as its requested root (creation time kept, hand-off time added).
//!
//! Automatic for eligible Windows launches; `KD4_SPECULATIVE_SHELL=0` retains
//! demand-driven startup without spare processes.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
#[cfg(windows)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use codex_utils_pty::SpawnedProcess;

/// Names the private pipe; the bootstrap removes it before caller code runs.
const BOOTSTRAP_PIPE_ENV: &str = "KD4_SPECULATIVE_SHELL_PIPE";
/// Marks a login launch; the bootstrap removes it before caller code runs.
const BOOTSTRAP_LOGIN_ENV: &str = "KD4_SPECULATIVE_SHELL_LOGIN";
/// Per-thread variable bound at handoff so spares can serve any thread.
const LATE_BOUND_ENV: &str = "CODEX_THREAD_ID";
const ENABLE_ENV: &str = "KD4_SPECULATIVE_SHELL";
/// Process-wide bound on idle speculative hosts.
#[cfg(windows)]
const POOL_CAP: usize = 2;
#[cfg(windows)]
const IDLE_LIMIT: Duration = Duration::from_secs(45);
/// Profile paths are resolved by PowerShell. Recheck a negative result periodically
/// instead of assuming the same launch key implies unchanged profile files.
#[cfg(windows)]
const PROFILE_RECHECK_INTERVAL: Duration = Duration::from_secs(45);
/// Don't wait for a speculative host longer than the startup it is meant to save.
#[cfg(windows)]
const PRE_COMMIT_TIMEOUT: Duration = Duration::from_millis(100);
/// Once commitment is attempted, allow time to acknowledge it but never retry cold.
#[cfg(windows)]
const COMMIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Screened one-line bootstrap. It warms the parser, connects to the private pipe,
/// reads `thread-id \n priority-class \n byte-length \n script`, and replies `R`
/// (ready, priority restored), `D` (declined) or `P` (non-empty login profile).
/// Only a ready host receiving `C` (commit) may reply `A` (accepted) and run.
#[cfg(windows)]
const BOOTSTRAP: &str = include_str!("speculative_shell_bootstrap.ps1");

fn enabled() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        cfg!(windows) && std::env::var_os(ENABLE_ENV).is_none_or(|value| value != "0")
    });
    *ENABLED
}

/// A positive grammar, not a list of introspection APIs: a child process, helper
/// or dynamically built expression could observe this process's startup arguments.
fn is_invocation_insensitive_script(script: &str) -> bool {
    use codex_shell_command::powershell::NATIVE_EXIT_CODE_EPILOGUE;
    use codex_shell_command::powershell::NATIVE_EXIT_CODE_PROLOGUE;
    use codex_shell_command::powershell::UTF8_OUTPUT_PREFIX;

    // Keep the whole invocation body well below Windows' command-line limit.
    // None of the admitted source can contain a Win32 argument-quoting escape.
    if script.len() > 1024 {
        return false;
    }
    let script = script.strip_prefix(UTF8_OUTPUT_PREFIX).unwrap_or(script);
    let script = script
        .strip_prefix(NATIVE_EXIT_CODE_PROLOGUE)
        .and_then(|body| body.strip_suffix(NATIVE_EXIT_CODE_EPILOGUE))
        .unwrap_or(script)
        .trim_matches([' ', '\t']);

    if let Some(literal) = script
        .strip_prefix('\'')
        .and_then(|body| body.strip_suffix('\''))
    {
        return literal.bytes().all(|byte| {
            matches!(byte, b' '..=b'~') && !matches!(byte, b'\'' | b'"' | b'`' | b'\\')
        });
    }

    let Some((keyword, status)) = script.split_once(' ') else {
        return false;
    };
    keyword.eq_ignore_ascii_case("exit")
        && !status.is_empty()
        && status.len() <= 3
        && (status.len() == 1 || !status.starts_with('0'))
        && status.bytes().all(|byte| byte.is_ascii_digit())
        && status.parse::<u8>().is_ok()
}

/// Everything that shapes a launch except the script and the late-bound thread id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpeculativeShellKey {
    program: String,
    flags: Vec<String>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    arg0: Option<String>,
}

/// One eligible launch: its key, exact script and late-bound thread id.
pub(crate) struct SpeculativeLaunch<'a> {
    pub(crate) key: SpeculativeShellKey,
    script: &'a str,
    thread_id: String,
}

impl SpeculativeShellKey {
    /// Accepts only invocation-insensitive inline pwsh `-Command` launches.
    pub(crate) fn for_launch<'a>(
        command: &'a [String],
        cwd: &Path,
        env: &HashMap<String, String>,
        arg0: &Option<String>,
    ) -> Option<SpeculativeLaunch<'a>> {
        if !enabled() {
            return None;
        }
        let (program, rest) = command.split_first()?;
        let (script, flags) = rest.split_last()?;
        let name = Path::new(program).file_name()?.to_str()?.to_ascii_lowercase();
        if !matches!(name.as_str(), "pwsh.exe" | "pwsh") {
            return None;
        }
        let lowered = flags
            .iter()
            .map(|flag| flag.to_ascii_lowercase())
            .collect::<Vec<_>>();
        let lowered = lowered.iter().map(String::as_str).collect::<Vec<_>>();
        if !matches!(
            lowered.as_slice(),
            ["-noninteractive", "-command"] | ["-noprofile", "-noninteractive", "-command"]
        ) || script == "-"
            || env.keys().any(|key| {
                key.eq_ignore_ascii_case(BOOTSTRAP_PIPE_ENV)
                    || key.eq_ignore_ascii_case(BOOTSTRAP_LOGIN_ENV)
            })
        {
            return None;
        }
        if !is_invocation_insensitive_script(script) {
            tracing::debug!(target: "codex_speculative_shell", outcome = "ineligible_script", "speculative shell not used");
            return None;
        }
        // A same-named wrapper executable can inspect its arguments before any
        // PowerShell code runs. Match the trusted host in the actual launch state.
        if !codex_shell_command::powershell::is_trusted_powershell_executable_in_state(
            program, cwd, env,
        ) {
            tracing::debug!(target: "codex_speculative_shell", outcome = "untrusted_executable", "speculative shell not used");
            return None;
        }
        let mut thread_ids = env
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(LATE_BOUND_ENV));
        let thread_id = match (thread_ids.next(), thread_ids.next()) {
            (None, _) => String::new(),
            // Exactly one, canonically named, single-line value can be late-bound.
            (Some((key, value)), None)
                if key == LATE_BOUND_ENV && !value.is_empty() && !value.contains(['\r', '\n']) =>
            {
                value.clone()
            }
            _ => return None,
        };
        Some(SpeculativeLaunch {
            key: Self {
                program: program.clone(),
                flags: flags.to_vec(),
                cwd: cwd.to_path_buf(),
                env: env
                    .iter()
                    .filter(|(key, _)| !key.eq_ignore_ascii_case(LATE_BOUND_ENV))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                arg0: arg0.clone(),
            },
            script: script.as_str(),
            thread_id,
        })
    }

    #[cfg(windows)]
    fn is_login(&self) -> bool {
        !self
            .flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("-noprofile"))
    }
}

#[cfg(windows)]
struct Prepared {
    key: SpeculativeShellKey,
    process: SpawnedProcess,
    /// The host's OS process id; the only client allowed to receive the script.
    pid: u32,
    /// Start record, adopted by the consuming call's scope on acceptance.
    observation: codex_utils_pty::process_observation::ObservedProcess,
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    generation: u64,
    started: Instant,
    /// Priority class to restore before caller code; 0 when the host was not lowered.
    restore_class: u32,
}

/// Keep the expiry attached to idle membership, not to the process lifetime.
#[cfg(windows)]
struct IdleSpare {
    prepared: Prepared,
    _expiry: tokio_util::task::AbortOnDropHandle<()>,
}

#[cfg(windows)]
#[derive(Default)]
struct SparePool {
    /// Oldest first.
    spares: Vec<IdleSpare>,
    profile_declines: Vec<(SpeculativeShellKey, Instant)>,
}

#[cfg(windows)]
enum Admission {
    FreeSlot,
    Replace(usize),
}

#[cfg(windows)]
impl SparePool {
    fn admission(&self, key: &SpeculativeShellKey) -> Option<Admission> {
        let now = Instant::now();
        if self
            .profile_declines
            .iter()
            .any(|(declined, until)| declined == key && *until > now)
        {
            return None;
        }
        if self.spares.len() < POOL_CAP {
            return Some(Admission::FreeSlot);
        }
        if self.spares.iter().any(|spare| spare.prepared.key == *key) {
            return None;
        }
        // A missing key can acquire one slot, but its second spare must not
        // evict the last spare of another key. The oldest is the victim when
        // both slots serve the same key or neither key matches.
        Some(Admission::Replace(0))
    }

    fn decline_profile(&mut self, key: &SpeculativeShellKey) -> Vec<Prepared> {
        let now = Instant::now();
        self.profile_declines
            .retain(|(declined, until)| declined != key && *until > now);
        if self.profile_declines.len() == POOL_CAP {
            self.profile_declines.remove(0);
        }
        self.profile_declines
            .push((key.clone(), now + PROFILE_RECHECK_INTERVAL));
        self.spares
            .extract_if(.., |spare| spare.prepared.key == *key)
            .map(|spare| spare.prepared)
            .collect()
    }
}

#[cfg(windows)]
static POOL: LazyLock<tokio::sync::Mutex<SparePool>> =
    LazyLock::new(|| tokio::sync::Mutex::new(SparePool::default()));
/// Reserve the only in-flight startup before checking admission. Demand can
/// still take idle hosts, and a failed replacement leaves its victim available.
#[cfg(windows)]
static TOP_UP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(windows)]
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Dropping a host handle terminates its job synchronously; keep that off async
/// workers and outside the pool lock.
#[cfg(windows)]
fn retire<T: Send + 'static>(value: T) {
    drop(tokio::task::spawn_blocking(move || drop(value)));
}

pub(crate) const SPECULATIVE_COMMIT_UNCERTAIN_MESSAGE: &str =
    "Speculative shell commit was not confirmed; the command may have run. Inspect its effects before retrying.";

/// Kept by the dispatch observer as well as the handoff, so aborting the
/// latter cannot erase a commit whose acknowledgement was never seen.
#[derive(Clone)]
pub(crate) struct SpeculativeCommitWatch(Option<Arc<AtomicBool>>);

tokio::task_local! {
    static COMMIT_WATCH: SpeculativeCommitWatch;
}

impl SpeculativeCommitWatch {
    pub(crate) fn new(observe: bool) -> Self {
        Self((observe && enabled()).then(Arc::default))
    }

    pub(crate) fn current_or_new() -> Self {
        COMMIT_WATCH
            .try_with(Clone::clone)
            .unwrap_or_else(|_| Self::new(true))
    }

    pub(crate) async fn scope<F: std::future::Future>(self, future: F) -> F::Output {
        if self.0.is_some() {
            COMMIT_WATCH.scope(self, future).await
        } else {
            future.await
        }
    }

    pub(crate) fn is_uncertain(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|state| state.load(Ordering::Acquire))
    }

    #[cfg(windows)]
    fn set_uncertain(uncertain: bool) {
        let _ = COMMIT_WATCH.try_with(|watch| {
            if let Some(state) = &watch.0 {
                state.store(uncertain, Ordering::Release);
            }
        });
    }
}

/// Once checked out, a host and pipe cannot be put back into the idle pool:
/// the bootstrap may already have consumed a prefix. Retire them together off
/// the async worker even when cancellation drops the handoff mid-protocol.
#[cfg(windows)]
struct CheckedOutSpare(Option<Prepared>);

#[cfg(windows)]
impl Drop for CheckedOutSpare {
    fn drop(&mut self) {
        if let Some(prepared) = self.0.take() {
            retire(prepared);
        }
    }
}

/// Per-session lookahead state; spares themselves are process-wide.
#[derive(Default)]
pub(crate) struct SpeculativeShellSlot {
    last_key: StdMutex<Option<SpeculativeShellKey>>,
}

impl SpeculativeShellSlot {
    /// Hands the launch's script to a matching spare. Only `Ok(None)` permits
    /// an ordinary launch; `Err` means the command may already have run.
    #[cfg(windows)]
    pub(crate) async fn take_and_hand_off(
        &self,
        launch: &SpeculativeLaunch<'_>,
    ) -> std::io::Result<Option<SpawnedProcess>> {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;

        enum Reply {
            Accepted,
            Declined,
            DeclinedProfile,
        }

        let prepared = {
            let mut pool = POOL.lock().await;
            let Some(index) = pool
                .spares
                .iter()
                .position(|spare| spare.prepared.key == launch.key)
            else {
                return Ok(None);
            };
            pool.spares.remove(index).prepared
        };
        let mut checked_out = CheckedOutSpare(Some(prepared));
        let Prepared { process, pid, pipe, started, restore_class, .. } =
            checked_out.0.as_mut().expect("checked-out spare");
        let started = *started;
        let handoff_started = Instant::now();
        let mut commit_attempted = false;
        let outcome = async {
            let declined = tokio::time::timeout(PRE_COMMIT_TIMEOUT, async {
                // A host that died during startup must not hold the launch until the
                // handoff deadline; its exit releases the ordinary fallback at once.
                tokio::select! {
                    connected = pipe.connect() => connected?,
                    () = async {
                        while !process.session.has_exited() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    } => return Err(std::io::Error::other("speculative host exited before handoff")),
                }
                // Only the host itself may receive the script.
                if !pipe_client_is(pipe, *pid) {
                    return Err(std::io::Error::other(
                        "handoff pipe client is not the speculative host",
                    ));
                }
                let bytes = launch.script.as_bytes();
                let header = format!("{}\n{}\n{}\n", launch.thread_id, restore_class, bytes.len());
                pipe.write_all(header.as_bytes()).await?;
                pipe.write_all(bytes).await?;
                pipe.flush().await?;
                let mut reply = [0_u8; 1];
                pipe.read_exact(&mut reply).await?;
                Ok::<_, std::io::Error>(match reply[0] {
                    b'R' => None,
                    b'P' => Some(Reply::DeclinedProfile),
                    _ => Some(Reply::Declined),
                })
            })
            .await
            .map_err(|_| std::io::ErrorKind::TimedOut)??;
            if let Some(declined) = declined {
                return Ok(declined);
            }

            // The write can reach the host even if the deadline or a later
            // pipe failure prevents us from seeing its acknowledgement.
            commit_attempted = true;
            SpeculativeCommitWatch::set_uncertain(true);
            tokio::time::timeout(COMMIT_TIMEOUT, async {
                let mut reply = [0_u8; 1];
                pipe.write_all(b"C").await?;
                pipe.flush().await?;
                pipe.read_exact(&mut reply).await?;
                if reply[0] != b'A' {
                    return Err(std::io::Error::other("unexpected speculative shell commit reply"));
                }
                Ok(Reply::Accepted)
            })
            .await
            .map_err(|_| std::io::ErrorKind::TimedOut)?
        }
        .await;
        let handoff_ms = handoff_started.elapsed().as_secs_f64() * 1000.0;
        let lead_ms = handoff_started.duration_since(started).as_secs_f64() * 1000.0;
        let reason = match outcome {
            Ok(Reply::Accepted) => {
                // The host now runs this call's command: record it as this call's
                // requested root, as an ordinary launch here would be.
                SpeculativeCommitWatch::set_uncertain(false);
                let Prepared { observation, process, pipe, .. } =
                    checked_out.0.take().expect("acknowledged checked-out spare");
                observation.adopt_into_current_scope();
                tracing::info!(target: "codex_speculative_shell", outcome = "accepted", handoff_ms, lead_ms, "speculative shell accepted");
                retire(pipe);
                return Ok(Some(process));
            }
            Ok(Reply::DeclinedProfile) => {
                let stale = POOL.lock().await.decline_profile(&launch.key);
                retire(stale);
                "declined_profile".to_string()
            }
            Ok(Reply::Declined) => "declined".to_string(),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => "timeout".to_string(),
            Err(error) => format!("failed: {error}"),
        };
        drop(checked_out);
        if commit_attempted {
            tracing::warn!(target: "codex_speculative_shell", outcome = "commit_uncertain", %reason, handoff_ms, lead_ms, "speculative shell commit unconfirmed");
            return Err(std::io::Error::other(format!(
                "speculative shell commit was not confirmed ({reason}); the command may have run. Inspect its effects before retrying."
            )));
        }
        tracing::info!(target: "codex_speculative_shell", outcome = %reason, handoff_ms, lead_ms, "speculative shell not used");
        Ok(None)
    }

    #[cfg(not(windows))]
    pub(crate) async fn take_and_hand_off(
        &self,
        _launch: &SpeculativeLaunch<'_>,
    ) -> std::io::Result<Option<SpawnedProcess>> {
        Ok(None)
    }

    /// Tops up spares for the key just launched.
    pub(crate) fn replenish(&self, key: SpeculativeShellKey) {
        *self
            .last_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(key.clone());
        #[cfg(windows)]
        tokio::spawn(top_up(key));
        #[cfg(not(windows))]
        let _ = key;
    }

    /// Lookahead: an announced shell-capable call re-arms this session's last key.
    pub(crate) fn prime(&self) {
        if !enabled() {
            return;
        }
        let Some(key) = self
            .last_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        #[cfg(windows)]
        tokio::spawn(top_up(key));
        #[cfg(not(windows))]
        let _ = key;
    }
}

/// Whether the connected client of `pipe` is process `pid`.
#[cfg(windows)]
fn pipe_client_is(pipe: &tokio::net::windows::named_pipe::NamedPipeServer, pid: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    let mut client = 0_u32;
    // SAFETY: the handle is the live server end owned by `pipe`; the out-pointer is
    // a valid u32 on this stack frame.
    let ok = unsafe {
        windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(
            pipe.as_raw_handle(),
            &mut client,
        )
    };
    ok != 0 && pid != 0 && client == pid
}

#[cfg(windows)]
async fn top_up(key: SpeculativeShellKey) {
    let _reservation = TOP_UP.lock().await;
    for _ in 0..POOL_CAP {
        if !prepare(&key).await {
            return;
        }
    }
}

/// Adds one spare while the caller holds the startup reservation.
#[cfg(windows)]
async fn prepare(key: &SpeculativeShellKey) -> bool {
    use tokio::net::windows::named_pipe::ServerOptions;
    if POOL.lock().await.admission(key).is_none() {
        return false;
    }
    let name = format!("kd4-speculative-shell-{}", uuid::Uuid::new_v4().simple());
    let pipe = match ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .create(format!(r"\\.\pipe\{name}"))
    {
        Ok(pipe) => pipe,
        Err(error) => {
            tracing::info!(target: "codex_speculative_shell", outcome = "pipe_failed", %error, "speculative shell not prepared");
            return false;
        }
    };
    let mut env = key
        .env
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<HashMap<_, _>>();
    env.insert(BOOTSTRAP_PIPE_ENV.to_string(), name);
    // Never run profile code speculatively; the bootstrap verifies that a login
    // launch's profiles are empty before accepting.
    let mut args = Vec::with_capacity(key.flags.len() + 2);
    if key.is_login() {
        env.insert(BOOTSTRAP_LOGIN_ENV.to_string(), "1".to_string());
        args.push("-NoProfile".to_string());
    }
    args.extend(key.flags.iter().cloned());
    args.push(BOOTSTRAP.trim_end().to_string());
    let started = Instant::now();
    // The host runs below normal until handoff so speculative startup yields to
    // demand work; the bootstrap restores the class Windows assigned at creation
    // (parent, job and image-execution policy included) before running caller code.
    let (process, pid, observation) =
        match codex_utils_pty::pipe::spawn_process_no_stdin_lowered_until_handoff(
            &key.program,
            &args,
            &key.cwd,
            &env,
            &key.arg0,
        )
        .await
        {
            Ok(launched) => launched,
            Err(error) => {
                tracing::info!(target: "codex_speculative_shell", outcome = "spawn_failed", %error, "speculative shell not prepared");
                return false;
            }
        };
    let restore_class = process.session.deferred_priority_class().unwrap_or(0);
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let evicted = {
        let mut pool = POOL.lock().await;
        let evicted = match pool.admission(key) {
            Some(Admission::FreeSlot) => None,
            Some(Admission::Replace(index)) => Some(pool.spares.remove(index).prepared),
            None => {
                // A handoff may have declined this login key during the spawn.
                drop(pool);
                retire((process, observation, pipe));
                return false;
            }
        };
        let idle_deadline = tokio::time::Instant::now() + IDLE_LIMIT;
        let expiry = tokio::spawn(async move {
            tokio::time::sleep_until(idle_deadline).await;
            let expired = {
                let mut pool = POOL.lock().await;
                pool.spares
                    .iter()
                    .position(|spare| spare.prepared.generation == generation)
                    .map(|index| pool.spares.remove(index).prepared)
            };
            if let Some(expired) = expired {
                tracing::info!(target: "codex_speculative_shell", outcome = "expired", generation, "speculative shell expired");
                retire(expired);
            }
        });
        pool.spares.push(IdleSpare {
            prepared: Prepared {
                key: key.clone(),
                process,
                pid,
                observation,
                pipe,
                generation,
                started,
                restore_class,
            },
            _expiry: tokio_util::task::AbortOnDropHandle::new(expiry),
        });
        evicted
    };
    if let Some(evicted) = evicted {
        tracing::info!(target: "codex_speculative_shell", outcome = "evicted", generation = evicted.generation, "speculative shell evicted");
        retire(evicted);
    }
    tracing::info!(target: "codex_speculative_shell", outcome = "prepared", generation, "speculative shell prepared");
    true
}

/// Response items that announce shell-capable work before their input completes.
pub(crate) fn announces_shell_work(item: &codex_protocol::models::ResponseItem) -> bool {
    use codex_protocol::models::ResponseItem;
    match item {
        ResponseItem::FunctionCall { name, .. } => name == "exec_command",
        ResponseItem::CustomToolCall { name, .. } => name == "exec",
        _ => false,
    }
}

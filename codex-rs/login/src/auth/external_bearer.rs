use super::manager::CodexAuth;
use super::manager::ExternalAuth;
use super::manager::ExternalAuthFuture;
use super::manager::ExternalAuthRefreshContext;
use codex_protocol::config_types::ModelProviderAuthInfo;
use std::fmt;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;

#[derive(Clone)]
pub(crate) struct BearerTokenRefresher {
    state: Arc<ExternalBearerAuthState>,
}

impl BearerTokenRefresher {
    pub(crate) fn new(config: ModelProviderAuthInfo) -> Self {
        Self {
            state: Arc::new(ExternalBearerAuthState::new(config)),
        }
    }

    async fn resolve(&self) -> io::Result<CodexAuth> {
        self.acquire(/*forced*/ false).await
    }

    async fn refresh(&self, _context: ExternalAuthRefreshContext) -> io::Result<CodexAuth> {
        self.acquire(/*forced*/ true).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "one bounded provider command owns the cache and publishes its success or failure to waiters"
    )]
    async fn acquire(&self, forced: bool) -> io::Result<CodexAuth> {
        let caller = self.state.callers.fetch_add(1, Ordering::Relaxed);
        let mut cache = self.state.cache.lock().await;
        if let Some(failure) = cache.failure.as_ref()
            && caller < failure.joined_callers
        {
            return Err(io::Error::new(failure.kind, failure.message.clone()));
        }
        if let Some(token) = cache.token.as_ref()
            && (caller < token.joined_callers
                || (!forced
                    && self.state.config.refresh_interval()
                        .is_none_or(|interval| token.fetched_at.elapsed() < interval)))
        {
            return Ok(CodexAuth::from_command_bearer(
                &token.access_token,
                &self.state.authority,
                token.acquisition,
            ));
        }

        // Once a forced refresh starts, neither its failure nor cancellation
        // can expose the rejected cached bearer. Dropping the command future
        // hands its process tree to native cleanup; an overlapping waiter can take over.
        if forced {
            cache.token = None;
            // The manager may still hold the rejected bearer. Retire that
            // authority before the command future can be dropped.
            self.state.authority.fetch_add(1, Ordering::Release);
        }
        let result = run_provider_auth_command(&self.state.config).await;
        let joined_callers = self.state.callers.load(Ordering::Relaxed);
        let acquisition = self.state.authority.fetch_add(1, Ordering::Release) + 1;
        match result {
            Ok(access_token) => {
                let auth = CodexAuth::from_command_bearer(
                    &access_token,
                    &self.state.authority,
                    acquisition,
                );
                cache.token = Some(CachedExternalBearerToken {
                    access_token,
                    fetched_at: Instant::now(),
                    joined_callers,
                    acquisition,
                });
                cache.failure = None;
                Ok(auth)
            }
            Err(error) => {
                cache.failure = Some(ExternalBearerFailure {
                    joined_callers,
                    kind: error.kind(),
                    message: error.to_string(),
                });
                Err(error)
            }
        }
    }
}

impl ExternalAuth for BearerTokenRefresher {
    fn resolve(&self) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(BearerTokenRefresher::resolve(self))
    }

    fn refresh(&self, context: ExternalAuthRefreshContext) -> ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(BearerTokenRefresher::refresh(self, context))
    }
}

impl fmt::Debug for BearerTokenRefresher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BearerTokenRefresher")
            .finish_non_exhaustive()
    }
}

struct ExternalBearerAuthState {
    config: ModelProviderAuthInfo,
    authority: Arc<AtomicU64>,
    callers: AtomicU64,
    cache: Mutex<ExternalBearerCache>,
}

impl ExternalBearerAuthState {
    fn new(config: ModelProviderAuthInfo) -> Self {
        Self {
            config,
            authority: Arc::new(AtomicU64::new(0)),
            callers: AtomicU64::new(0),
            cache: Mutex::default(),
        }
    }
}

#[derive(Default)]
struct ExternalBearerCache {
    token: Option<CachedExternalBearerToken>,
    failure: Option<ExternalBearerFailure>,
}

struct ExternalBearerFailure {
    joined_callers: u64,
    kind: io::ErrorKind,
    message: String,
}

struct CachedExternalBearerToken {
    access_token: String,
    fetched_at: Instant,
    joined_callers: u64,
    acquisition: u64,
}

async fn run_provider_auth_command(config: &ModelProviderAuthInfo) -> io::Result<String> {
    let program = resolve_provider_auth_program(&config.command, &config.cwd)?;
    let mut command = Command::new(&program);
    command.args(&config.args).current_dir(config.cwd.as_path());
    configure_provider_stdio(&mut command);
    let deadline = tokio::time::Instant::now() + config.timeout();
    let (status, stdout) = tokio::time::timeout_at(deadline, async {
        let mut owned = spawn_provider_tree(command, deadline).await?;
        let mut stdout = owned.child_mut().stdout.take().ok_or_else(|| {
            io::Error::other("provider auth stdout was not captured")
        })?;
        // Drain and observe the root concurrently. On root exit, terminate the
        // tree before waiting for EOF, so inherited writers cannot stall auth.
        tokio::try_join!(owned.finish(), async {
            const MAX_TOKEN_BYTES: u64 = 1024 * 1024;
            let mut bytes = Vec::new();
            (&mut stdout).take(MAX_TOKEN_BYTES + 1).read_to_end(&mut bytes).await?;
            if bytes.len() as u64 > MAX_TOKEN_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "provider auth token exceeds 1 MiB byte limit",
                ));
            }
            Ok(bytes)
        })
    })
    .await
    .map_err(|_| {
        io::Error::other(format!(
            "provider auth command `{}` timed out after {} ms",
            config.command,
            config.timeout_ms.get()
        ))
    })?
    .map_err(|err| {
        io::Error::other(format!(
            "provider auth command `{}` failed: {err}",
            config.command
        ))
    })?;

    if !status.success() {
        return Err(io::Error::other(format!(
            "provider auth command `{}` exited with status {status} (stderr withheld)",
            config.command
        )));
    }

    let stdout = String::from_utf8(stdout).map_err(|_| {
        io::Error::other(format!(
            "provider auth command `{}` wrote non-UTF-8 data to stdout",
            config.command
        ))
    })?;
    let access_token = stdout.trim().to_string();
    if access_token.is_empty() {
        return Err(io::Error::other(format!(
            "provider auth command `{}` produced an empty token",
            config.command
        )));
    }

    Ok(access_token)
}

fn configure_provider_stdio(command: &mut Command) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        // No raw helper stderr is surfaced; discard it without buffering it.
        .stderr(Stdio::null())
        .kill_on_drop(true);
}

// Keep native custody across both the launch handoff and the async stdout wait.
// The PTY owner registers cleanup synchronously, before returning its observer.
struct ProviderTree {
    root: Option<(tokio::process::Child, codex_utils_pty::ManagedRootProcess)>,
    contained: bool,
}

impl ProviderTree {
    fn child_mut(&mut self) -> &mut tokio::process::Child {
        &mut self.root.as_mut().expect("provider root is still owned").0
    }

    async fn finish(mut self) -> io::Result<std::process::ExitStatus> {
        let status = self.child_mut().wait().await?;
        let (child, tree) = self.root.take().expect("provider root is still owned");
        tree.terminate_and_reap(child).await?;
        Ok(status)
    }
}

impl Drop for ProviderTree {
    fn drop(&mut self) {
        if let Some((child, tree)) = self.root.take() {
            if self.contained {
                drop(tree.terminate_and_reap(child));
            } else {
                drop(tree.cleanup_after_failed_attach(child));
            }
        }
    }
}

async fn spawn_provider_tree(
    mut command: Command,
    deadline: tokio::time::Instant,
) -> io::Result<ProviderTree> {
    let time_left = deadline.saturating_duration_since(tokio::time::Instant::now());
    codex_utils_pty::run_windows_process_operation(time_left, move || {
        let tree = codex_utils_pty::ManagedRootProcess::reserve()?;
        tree.require_descendant_containment()?;
        let check_deadline = || {
            if tokio::time::Instant::now() >= deadline {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "provider startup timed out",
                ))
            } else {
                Ok(())
            }
        };
        check_deadline()?;
        command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
        let child = command.spawn()?;
        let mut owned = ProviderTree {
            root: Some((child, tree)),
            contained: false,
        };
        let (child, tree) = owned.root.as_ref().expect("provider root is still owned");
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("provider child has no PID"))?;
        check_deadline()?;
        tree.attach_and_resume(pid)?;
        owned.contained = true;
        Ok(owned)
    })
    .await
}

fn resolve_provider_auth_program(command: &str, cwd: &Path) -> io::Result<PathBuf> {
    let path = Path::new(command);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }

    if path.components().count() > 1 {
        return Ok(cwd.join(path));
    }

    Ok(PathBuf::from(command))
}


use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::future::Future;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use crate::StateDbHandle;
use crate::exec_env::exec_env_policy_from_shell_policy;
use crate::rollout::list::find_thread_path_by_id_str;
use crate::session::turn_context::TurnEnvironment;
use crate::shell::Shell;
use crate::shell::ShellType;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use codex_exec_server::CreateDirectoryOptions;
use codex_exec_server::Environment;
use codex_exec_server::ExecBackend;
use codex_exec_server::ExecEnvPolicy;
use codex_exec_server::ExecOutputStream;
use codex_exec_server::ExecParams;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::RemoveOptions;
use codex_otel::SessionTelemetry;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_pty::ManagedRootProcess;
use codex_utils_pty::WINDOWS_CREATE_SUSPENDED;
use codex_utils_pty::configure_windows_command_args;
use codex_utils_pty::run_windows_process_operation;
use futures::FutureExt;
use tokio::fs;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout_at;
use tracing::Instrument;
use tracing::info_span;

#[derive(Clone)]
pub(crate) struct ShellSnapshot {
    config: Option<Arc<ShellSnapshotConfig>>,
    tasks: tokio_util::task::TaskTracker,
    builder_tasks: tokio_util::task::TaskTracker,
}

struct ShellSnapshotConfig {
    codex_home: AbsolutePathBuf,
    session_id: ThreadId,
    session_telemetry: SessionTelemetry,
    state_db: Option<StateDbHandle>,
    environment_variables: HashMap<String, String>,
    remote_environment_policy: ExecEnvPolicy,
    shell_environment_policy: ShellEnvironmentPolicy,
    tasks: tokio_util::task::TaskTracker,
    builder_tasks: tokio_util::task::TaskTracker,
}

pub(crate) struct ShellSnapshotFile {
    location: ShellSnapshotLocation,
    contents: String,
}

/// Immutable capture identity, kept beside both ready and pending artifacts.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShellSnapshotOrigin {
    pub(crate) policy: ShellEnvironmentPolicy,
    pub(crate) shell: Shell,
}

enum ShellSnapshotLocation {
    Local {
        path: AbsolutePathBuf,
        tasks: tokio_util::task::TaskTracker,
        runtime: tokio::runtime::Handle,
    },
    Remote {
        path: PathUri,
        filesystem: Arc<dyn ExecutorFileSystem>,
        tasks: tokio_util::task::TaskTracker,
        runtime: tokio::runtime::Handle,
    },
}

const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);
const SNAPSHOT_RETENTION: Duration = Duration::from_secs(60 * 60 * 24);
const MAX_CLEANUP_LIVE_ROLLOUTS: usize = 128;
const SNAPSHOT_DIR: &str = "shell_snapshots";
const EXCLUDED_EXPORT_VARS: &[&str] = &["PWD", "OLDPWD"];
pub(crate) const CMD_SNAPSHOT_FORMAT_HEADER: &str = "@rem Codex Cmd snapshot format: 1";
const CMD_SNAPSHOT_V2_HEADER: &str = "@rem Codex Cmd snapshot format: 2";
const CMD_CAPTURE_MARKER: &str = "# Codex structured Cmd environment: ";
const REMOTE_SNAPSHOT_DIR: &str = ".codex-shell-snapshots";

impl ShellSnapshotConfig {
    async fn build_file(
        &self,
        build: impl Future<Output = std::result::Result<ShellSnapshotFile, &'static str>>
            + Send
            + 'static,
    ) -> std::result::Result<ShellSnapshotFile, &'static str> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        // A cancelled waiter cannot leave a file in a completed task's output.
        // If the handoff fails, drop the file before this builder is retired.
        drop(self.builder_tasks.spawn(async move {
            let _ = sender.send(build.await);
        }));
        receiver.await.map_err(|_| "write_failed")?
    }
}

impl ShellSnapshot {
    pub(crate) fn new(
        codex_home: AbsolutePathBuf,
        session_id: ThreadId,
        session_telemetry: SessionTelemetry,
        state_db: Option<StateDbHandle>,
        environment_variables: HashMap<String, String>,
        shell_environment_policy: ShellEnvironmentPolicy,
    ) -> Self {
        let tasks = tokio_util::task::TaskTracker::new();
        let builder_tasks = tokio_util::task::TaskTracker::new();
        Self {
            config: Some(Arc::new(ShellSnapshotConfig {
                codex_home,
                session_id,
                session_telemetry,
                state_db,
                environment_variables,
                remote_environment_policy: exec_env_policy_from_shell_policy(
                    &shell_environment_policy,
                ),
                shell_environment_policy,
                tasks: tasks.clone(),
                builder_tasks: builder_tasks.clone(),
            })),
            tasks,
            builder_tasks,
        }
    }

    pub(crate) fn disabled() -> Self {
        Self {
            config: None,
            tasks: tokio_util::task::TaskTracker::new(),
            builder_tasks: tokio_util::task::TaskTracker::new(),
        }
    }

    pub(crate) fn origin(&self, environment: &TurnEnvironment) -> Option<ShellSnapshotOrigin> {
        let config = self.config.as_ref()?;
        let shell = environment.shell.as_ref()?;
        (shell.shell_type == ShellType::Cmd).then(|| ShellSnapshotOrigin {
            policy: config.shell_environment_policy.clone(),
            shell: shell.clone(),
        })
    }

    pub(crate) fn restrict_inherited(
        &self,
        environment: &mut TurnEnvironment,
        local_override: Option<&Shell>,
    ) {
        if !environment.environment.is_remote()
            && let Some(shell) = local_override
        {
            environment.shell = Some(shell.clone());
        }
        if self.config.is_none()
            || environment.shell_snapshot_origin.is_none()
            || environment.shell_snapshot_origin != self.origin(environment)
        {
            environment.shell_snapshot = futures::future::ready(None).boxed().shared();
            environment.shell_snapshot_origin = None;
        }
    }

    // Deletions are shared with inheriting sessions; builders and accepted
    // writes are drained only by the session that started them.
    pub(crate) fn cleanup_tasks(&self) -> tokio_util::task::TaskTracker {
        self.tasks.clone()
    }

    pub(crate) fn builder_tasks(&self) -> tokio_util::task::TaskTracker {
        self.builder_tasks.clone()
    }

    pub(crate) async fn build(
        self,
        environment: TurnEnvironment,
    ) -> Option<Arc<ShellSnapshotFile>> {
        let config = self.config.as_ref()?;
        let shell = environment.shell.clone()?;
        // Recreating function text loses variables and module session state.
        // Let execution use its configured profile until replay can preserve it.
        if shell.shell_type == ShellType::PowerShell {
            return None;
        }
        if environment.environment.is_remote() {
            Self::build_for_remote_environment(
                Arc::clone(config),
                environment.cwd().clone(),
                shell,
                Arc::clone(&environment.environment),
            )
            .await
        } else {
            let cwd = environment.cwd().to_abs_path().ok()?;
            Self::build_for_cwd(Arc::clone(config), cwd, shell).await
        }
    }

    async fn build_for_remote_environment(
        config: Arc<ShellSnapshotConfig>,
        cwd: PathUri,
        shell: Shell,
        environment: Arc<Environment>,
    ) -> Option<Arc<ShellSnapshotFile>> {
        let snapshot_span = info_span!("shell_snapshot", thread_id = %config.session_id);
        async {
            let timer = config
                .session_telemetry
                .start_timer("codex.shell_snapshot.duration_ms", &[]);
            let snapshot =
                ShellSnapshot::try_create_remote(&config, &cwd, &shell, environment).await;
            let success_tag = if snapshot.is_ok() { "true" } else { "false" };
            let _ = timer.map(|timer| timer.finish(&[("success", success_tag)]));
            let mut counter_tags = vec![("success", success_tag)];
            if let Some(failure_reason) = snapshot.as_ref().err() {
                counter_tags.push(("failure_reason", *failure_reason));
            }
            config
                .session_telemetry
                .counter("codex.shell_snapshot", /*inc*/ 1, &counter_tags);
            snapshot.ok().map(Arc::new)
        }
        .instrument(snapshot_span)
        .await
    }

    async fn build_for_cwd(
        config: Arc<ShellSnapshotConfig>,
        cwd: AbsolutePathBuf,
        shell: Shell,
    ) -> Option<Arc<ShellSnapshotFile>> {
        let snapshot_span = info_span!("shell_snapshot", thread_id = %config.session_id);
        async {
            let timer = config
                .session_telemetry
                .start_timer("codex.shell_snapshot.duration_ms", &[]);
            let owner = Arc::clone(&config);
            let snapshot = config
                .build_file(async move { ShellSnapshot::try_create(&owner, &cwd, &shell).await })
                .await;
            let success_tag = if snapshot.is_ok() { "true" } else { "false" };
            let _ = timer.map(|timer| timer.finish(&[("success", success_tag)]));
            let mut counter_tags = vec![("success", success_tag)];
            if let Some(failure_reason) = snapshot.as_ref().err() {
                counter_tags.push(("failure_reason", *failure_reason));
            }
            config
                .session_telemetry
                .counter("codex.shell_snapshot", /*inc*/ 1, &counter_tags);
            snapshot.ok().map(Arc::new)
        }
        .instrument(snapshot_span)
        .await
    }

    async fn try_create(
        config: &ShellSnapshotConfig,
        session_cwd: &AbsolutePathBuf,
        shell: &Shell,
    ) -> std::result::Result<ShellSnapshotFile, &'static str> {
        let session_id = config.session_id;
        let codex_home = &config.codex_home;
        // File to store the snapshot
        let extension = match shell.shell_type {
            ShellType::PowerShell => "ps1",
            ShellType::Cmd => "cmd",
            ShellType::Bash | ShellType::Zsh | ShellType::Sh => return Err("unsupported_shell"),
        };
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = codex_home
            .join(SNAPSHOT_DIR)
            .join(format!("{session_id}.{nonce}.{extension}"));
        let temp_path = codex_home
            .join(SNAPSHOT_DIR)
            .join(format!("{session_id}.tmp-{nonce}.{extension}"));

        // Clean the (unlikely) leaked snapshot files.
        let codex_home = codex_home.clone();
        let cleanup_session_id = session_id;
        let state_db = config.state_db.clone();
        tokio::spawn(async move {
            if let Err(err) =
                cleanup_stale_snapshots(&codex_home, cleanup_session_id, state_db).await
            {
                tracing::warn!("Failed to clean up shell snapshots: {err:?}");
            }
        });

        // Make the new snapshot.
        let snapshot = match write_shell_snapshot(
            shell,
            &temp_path,
            session_cwd,
            &config.environment_variables,
            config.tasks.clone(),
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::warn!(
                    "Failed to create shell snapshot for {}: {err:?}",
                    shell.name()
                );
                return Err("write_failed");
            }
        };
        tracing::info!(
            "Shell snapshot successfully created: {}",
            temp_path.display()
        );

        if let Err(err) =
            validate_snapshot(&temp_path).await
        {
            tracing::error!("Shell snapshot validation failed: {err:?}");
            return Err("validation_failed");
        }

        // The worker owns the file across rename, so cancellation cannot drop a
        // cleanup guard for the old path after the new path has been published.
        match tokio::task::spawn_blocking(move || {
            let mut snapshot = snapshot;
            let ShellSnapshotLocation::Local {
                path: owned_path, ..
            } = &mut snapshot.location
            else {
                unreachable!("local snapshot must own a local path");
            };
            std::fs::rename(&temp_path, &path)?;
            *owned_path = path;
            Ok::<_, std::io::Error>(snapshot)
        })
        .await
        {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(err)) => {
                tracing::warn!("Failed to finalize shell snapshot: {err:?}");
                Err("write_failed")
            }
            Err(err) => {
                tracing::warn!("Shell snapshot finalization worker failed: {err:?}");
                Err("write_failed")
            }
        }
    }

    async fn try_create_remote(
        config: &ShellSnapshotConfig,
        session_cwd: &PathUri,
        shell: &Shell,
        environment: Arc<Environment>,
    ) -> std::result::Result<ShellSnapshotFile, &'static str> {
        let extension = match shell.shell_type {
            ShellType::PowerShell => "ps1",
            ShellType::Cmd => "cmd",
            ShellType::Bash | ShellType::Zsh | ShellType::Sh => return Err("unsupported_shell"),
        };
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let directory = session_cwd.join(REMOTE_SNAPSHOT_DIR).map_err(|err| {
            tracing::warn!("Failed to resolve remote shell snapshot directory: {err:?}");
            "write_failed"
        })?;
        let path = directory
            .join(&format!("{}.{nonce}.{extension}", config.session_id))
            .map_err(|err| {
                tracing::warn!("Failed to resolve remote shell snapshot path: {err:?}");
                "write_failed"
            })?;
        let filesystem = environment.get_filesystem();
        if let Err(err) = filesystem
            .create_directory(&directory, CreateDirectoryOptions { recursive: true }, None)
            .await
        {
            tracing::warn!("Failed to create remote shell snapshot directory: {err:?}");
            return Err("write_failed");
        }

        let mut remote_env = HashMap::new();
        if let Some(thread_id) = config.environment_variables.get("CODEX_THREAD_ID") {
            remote_env.insert("CODEX_THREAD_ID".to_string(), thread_id.clone());
        }
        let raw_snapshot = match capture_snapshot_remote(
            shell,
            session_cwd,
            &remote_env,
            config.remote_environment_policy.clone(),
            environment.as_ref(),
            config.session_id,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::warn!("Failed to capture remote shell snapshot: {err:?}");
                return Err("write_failed");
            }
        };
        let contents = match format_snapshot(shell.shell_type, &raw_snapshot) {
            Ok(contents) => contents,
            Err(err) => {
                tracing::warn!("Failed to format remote shell snapshot: {err:?}");
                return Err("write_failed");
            }
        };
        // The write and its cleanup owner share one tracked task. Dropping the
        // caller cannot race deletion against an unacknowledged file creation.
        let snapshot = ShellSnapshotFile {
            location: ShellSnapshotLocation::Remote {
                path: path.clone(),
                filesystem: Arc::clone(&filesystem),
                tasks: config.tasks.clone(),
                runtime: tokio::runtime::Handle::current(),
            },
            contents,
        };
        let write_path = path.clone();
        let snapshot = config
            .build_file(async move {
                if let Err(err) = filesystem
                    .write_file(&write_path, snapshot.contents.as_bytes().to_vec(), None)
                    .await
                {
                    tracing::warn!("Failed to write remote shell snapshot: {err:?}");
                    return Err("write_failed");
                }
                Ok(snapshot)
            })
            .await?;
        let restored = match &snapshot.location {
            ShellSnapshotLocation::Remote { filesystem, .. } => {
                filesystem.read_file_bounded(&path, snapshot.contents.len(), None).await
            }
            ShellSnapshotLocation::Local { .. } => unreachable!("remote snapshot has a remote location"),
        };
        if !matches!(restored, Ok(Some(bytes)) if bytes == snapshot.contents.as_bytes()) {
            tracing::warn!("Remote shell snapshot verification failed");
            return Err("validation_failed");
        }

        Ok(snapshot)
    }
}

impl ShellSnapshotFile {
    pub(crate) fn local_path(&self) -> Option<&AbsolutePathBuf> {
        match &self.location {
            ShellSnapshotLocation::Local { path, .. } => Some(path),
            ShellSnapshotLocation::Remote { .. } => None,
        }
    }


    pub(crate) fn contents(&self) -> &str {
        &self.contents
    }
}

impl Drop for ShellSnapshotFile {
    fn drop(&mut self) {
        match &self.location {
            ShellSnapshotLocation::Local {
                path,
                tasks,
                runtime,
            } => {
                let path = path.clone();
                // Register synchronously at final release, but do the unlink
                // on the blocking pool. The cleanup drain waits for the unlink.
                drop(tasks.spawn_blocking_on(
                    move || {
                        if let Err(err) = std::fs::remove_file(&path) {
                            tracing::warn!("Failed to delete shell snapshot at {path:?}: {err:?}");
                        }
                    },
                    runtime,
                ));
            }
            ShellSnapshotLocation::Remote {
                path,
                filesystem,
                tasks,
                runtime,
            } => {
                let path = path.clone();
                let filesystem = Arc::clone(filesystem);
                // Register before returning from final-owner release. Each sharing
                // environment drains this tracker after releasing its cached snapshot.
                tasks.spawn_on(
                    async move {
                        if let Err(err) = filesystem
                            .remove(
                                &path,
                                RemoveOptions {
                                    recursive: false,
                                    force: true,
                                },
                                None,
                            )
                            .await
                        {
                            tracing::warn!(
                                "Failed to delete remote shell snapshot at {path}: {err:?}"
                            );
                        }
                    },
                    runtime,
                );
            }
        }
    }
}

async fn write_shell_snapshot(
    shell: &Shell,
    output_path: &AbsolutePathBuf,
    cwd: &AbsolutePathBuf,
    environment_variables: &HashMap<String, String>,
    tasks: tokio_util::task::TaskTracker,
) -> Result<ShellSnapshotFile> {
    let raw_snapshot = capture_snapshot(shell, cwd, environment_variables).await?;
    let snapshot = format_snapshot(shell.shell_type, &raw_snapshot)?;

    if let Some(parent) = output_path.parent() {
        let parent_display = parent.display();
        fs::create_dir_all(&parent)
            .await
            .with_context(|| format!("Failed to create snapshot parent {parent_display}"))?;
    }

    let path = output_path.clone();
    // Native creation and guard installation have no cancellation boundary.
    // The guard is installed only after create_new succeeds, never for a
    // pre-existing file, and remains with the actual write/sync owner.
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || write_local_snapshot_file(path, snapshot, tasks, runtime))
        .await?
        .map_err(Into::into)
}

fn write_local_snapshot_file(
    path: AbsolutePathBuf,
    contents: String,
    tasks: tokio_util::task::TaskTracker,
    runtime: tokio::runtime::Handle,
) -> std::io::Result<ShellSnapshotFile> {
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let snapshot = ShellSnapshotFile {
        location: ShellSnapshotLocation::Local {
            path,
            tasks,
            runtime,
        },
        contents,
    };
    let result = file
        .write_all(snapshot.contents.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    result?;
    Ok(snapshot)
}

// Take the environment from a child of the selected Cmd login shell, not
// from our own process. The Windows inbox helper serializes actual value
// boundaries, avoiding the lossy code page and the ambiguity of SET's lines.
fn cmd_capture_script() -> &'static str {
    static SCRIPT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let powershell = r#"
$ErrorActionPreference = 'Stop'
$map = @{}
foreach ($row in [Environment]::GetEnvironmentVariables().GetEnumerator()) {
    $map[[string] $row.Key] = [string] $row.Value
}
$json = ConvertTo-Json -InputObject $map -Compress
$utf8 = [Text.UTF8Encoding]::new($false, $true)
$encoded = [Convert]::ToBase64String($utf8.GetBytes($json))
$bytes = [Text.Encoding]::ASCII.GetBytes('# Codex structured Cmd environment: ' + $encoded + [char] 10)
$stream = [Console]::OpenStandardOutput()
$stream.Write($bytes, 0, $bytes.Length)
"#;
        let encoded = BASE64.encode(powershell.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>());
        format!(r#"@"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded}"#)
    });
    SCRIPT.as_str()
}

fn decode_snapshot_process_stdout(bytes: Vec<u8>) -> Result<String> {
    let marker = CMD_CAPTURE_MARKER.as_bytes();
    if let Some(index) = bytes.windows(marker.len()).rposition(|window| window == marker) {
        // Cmd AutoRun may have emitted arbitrary code-page diagnostics before
        // the structured marker. Only the final ASCII frame is authoritative.
        let frame = std::str::from_utf8(&bytes[index..])?;
        return Ok(frame.to_owned());
    }
    String::from_utf8(bytes).context("snapshot output was not UTF-8")
}

fn format_snapshot(shell_type: ShellType, raw_snapshot: &str) -> Result<String> {
    match shell_type {
        ShellType::Bash | ShellType::Zsh | ShellType::Sh => bail!("non-Windows shell snapshots are unsupported"),
        ShellType::PowerShell => bail!("PowerShell snapshot capture is disabled"),
        ShellType::Cmd => {}
    }
    let frame = raw_snapshot.strip_prefix(CMD_CAPTURE_MARKER)
        .and_then(|frame| frame.strip_suffix('\n'))
        .context("Cmd snapshot output was missing its complete structured frame")?;
    let json = BASE64.decode(frame)?;
    let mut environment: std::collections::BTreeMap<String, String> = serde_json::from_slice(&json)?;
    environment.retain(|name, value| {
        is_valid_cmd_environment_name(name)
            && !value.contains('\0')
            && !EXCLUDED_EXPORT_VARS.iter().any(|excluded| name.eq_ignore_ascii_case(excluded))
            && !name.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("__CODEX_"))
    });
    Ok(format!("{CMD_SNAPSHOT_V2_HEADER}\n{}\n", serde_json::to_string(&environment)?))
}

pub(crate) fn parse_cmd_snapshot_environment(snapshot: &str) -> Option<Vec<(String, String)>> {
    if let Some(json) = snapshot.strip_prefix(CMD_SNAPSHOT_V2_HEADER).and_then(|rest| rest.strip_prefix('\n')) {
        let values: std::collections::BTreeMap<String, String> = serde_json::from_str(json).ok()?;
        return values.iter().all(|(key, value)| is_valid_cmd_environment_name(key) && !value.contains('\0'))
            .then(|| values.into_iter().collect());
    }
    if !snapshot
        .lines()
        .any(|line| line == CMD_SNAPSHOT_FORMAT_HEADER)
    {
        return None;
    }
    Some(
        snapshot
            .lines()
            .filter_map(|line| line.strip_prefix("@set "))
            .filter_map(|assignment| assignment.split_once('='))
            .filter(|(name, _)| is_valid_cmd_environment_name(name))
            .map(|(name, value)| (name.to_string(), unescape_cmd_set_value(value)))
            .collect(),
    )
}

fn unescape_cmd_set_value(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        match (character, characters.peek().copied()) {
            ('%', Some('%')) => {
                characters.next();
                unescaped.push('%');
            }
            ('^', Some(escaped)) => {
                characters.next();
                unescaped.push(escaped);
            }
            _ => unescaped.push(character),
        }
    }
    unescaped
}

fn is_valid_cmd_environment_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|character| {
            matches!(
                character,
                '=' | '"'
                    | '%'
                    | '!'
                    | '^'
                    | '&'
                    | '|'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '\r'
                    | '\n'
                    | '\0'
            )
        })
}

async fn capture_snapshot(
    shell: &Shell,
    cwd: &AbsolutePathBuf,
    environment_variables: &HashMap<String, String>,
) -> Result<String> {
    let shell_type = shell.shell_type;
    match shell_type {
        ShellType::Bash | ShellType::Zsh | ShellType::Sh => {
            bail!("non-Windows shell snapshots are unsupported")
        }
        ShellType::PowerShell => bail!("PowerShell snapshot capture is disabled"),
        ShellType::Cmd => {
            run_shell_script(
                shell,
                cmd_capture_script(),
                cwd,
                environment_variables,
            )
            .await
        }
    }
}

async fn capture_snapshot_remote(
    shell: &Shell,
    cwd: &PathUri,
    environment_variables: &HashMap<String, String>,
    environment_policy: ExecEnvPolicy,
    environment: &Environment,
    session_id: ThreadId,
) -> Result<String> {
    let script = match shell.shell_type {
        ShellType::Bash | ShellType::Zsh | ShellType::Sh => {
            bail!("non-Windows shell snapshots are unsupported")
        }
        ShellType::PowerShell => bail!("PowerShell snapshot capture is disabled"),
        ShellType::Cmd => {
            cmd_capture_script()
                .to_string()
        }
    };
    run_remote_script_with_timeout(
        shell,
        &script,
        SNAPSHOT_TIMEOUT,
        /*use_login_shell*/ true,
        cwd,
        environment_variables,
        environment_policy,
        environment,
        session_id,
    )
    .await
}

async fn validate_snapshot(snapshot_path: &AbsolutePathBuf) -> Result<()> {
    let snapshot = fs::read_to_string(snapshot_path).await?;
    parse_cmd_snapshot_environment(&snapshot)
        .context("Cmd snapshot is not parseable")
        .map(|_| ())
}

async fn run_shell_script(
    shell: &Shell,
    script: &str,
    cwd: &AbsolutePathBuf,
    environment_variables: &HashMap<String, String>,
) -> Result<String> {
    run_script_with_timeout(
        shell,
        script,
        SNAPSHOT_TIMEOUT,
        /*use_login_shell*/ true,
        cwd,
        environment_variables,
    )
    .await
}

async fn run_script_with_timeout(
    shell: &Shell,
    script: &str,
    snapshot_timeout: Duration,
    use_login_shell: bool,
    cwd: &AbsolutePathBuf,
    environment_variables: &HashMap<String, String>,
) -> Result<String> {
    let timeout_deadline = tokio::time::Instant::now() + snapshot_timeout;
    let args = shell.derive_exec_args(script, use_login_shell)?;
    let args = clean_snapshot_shell_args(shell.shell_type, args, use_login_shell);
    let shell_name = shell.name();

    // Handler is kept as guard to control the drop. The `mut` pattern is required because .args()
    // returns a ref of handler.
    let mut handler = Command::new(&args[0]);
    let process_args = args[1..]
        .iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    configure_windows_command_args(handler.as_std_mut(), OsStr::new(&args[0]), &process_args);
    handler.stdin(Stdio::null());
    handler.current_dir(cwd);
    handler.env_clear();
    handler.envs(environment_variables);

    handler.kill_on_drop(true);
    handler.stdout(Stdio::piped());
    handler.stderr(Stdio::piped());
    handler.creation_flags(WINDOWS_CREATE_SUSPENDED | 0x0800_0000); // CREATE_NO_WINDOW

    let managed = timeout_at(
        timeout_deadline,
        ManagedRootProcess::reserve_with_reclaim_before(timeout_deadline),
    )
    .await
    .map_err(|_| anyhow!("Snapshot command timed out for {shell_name}"))?;
    if tokio::time::Instant::now() >= timeout_deadline {
        return Err(anyhow!("Snapshot command timed out for {shell_name}"));
    }
    let managed = managed?;
    let spawn_timeout = timeout_deadline.saturating_duration_since(tokio::time::Instant::now());
    let spawn = run_windows_process_operation(spawn_timeout, move || {
        // A timed-out JoinHandle does not cancel a queued blocking operation.
        // Check the original budget at native admission, not just at enqueue.
        if tokio::time::Instant::now() >= timeout_deadline {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "snapshot deadline expired before native process creation",
            ));
        }
        let child = handler.spawn()?;
        Ok(child)
    });
    let mut child = timeout_at(timeout_deadline, spawn)
        .await
        .map_err(|_| anyhow!("Snapshot command timed out for {shell_name}"))?
        .with_context(|| format!("Failed to execute {shell_name}"))?;
    let containment = child
        .id()
        .context("Snapshot command had no process id")
        .and_then(|process_id| {
            // Creation may finish just before expiry while its waiter is not polled.
            if tokio::time::Instant::now() >= timeout_deadline {
                bail!("Snapshot command timed out for {shell_name}");
            }
            managed
                .attach_and_resume(process_id)
                .context("Failed to contain snapshot command")
        });
    if let Err(error) = containment {
        let cleanup = managed.cleanup_after_failed_attach(child);
        finish_snapshot_cleanup_before(timeout_deadline, async move {
            if let Err(cleanup_error) = cleanup.await {
                tracing::warn!("Failed to clean up uncontained snapshot child: {cleanup_error}");
            }
        })
        .await;
        return Err(error);
    }

    let output = timeout_at(timeout_deadline, async {
        let mut stdout = child
            .stdout
            .take()
            .context("Snapshot command stdout was not piped")?;
        let mut stderr = child
            .stderr
            .take()
            .context("Snapshot command stderr was not piped")?;
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        let (status, (), ()) = tokio::try_join!(
            child.wait(),
            read_snapshot_output_bounded(&mut stdout, &mut stdout_bytes),
            read_snapshot_output_bounded(&mut stderr, &mut stderr_bytes),
        )?;
        Ok::<_, anyhow::Error>((status, stdout_bytes, stderr_bytes))
    })
    .await;

    let (status, stdout, stderr) = match output {
        Ok(Ok(output)) => output,
        failure => {
            let cleanup = managed.terminate_and_reap(child);
            finish_snapshot_cleanup_before(timeout_deadline, async move {
                if let Err(error) = cleanup.await {
                    tracing::warn!("Failed to settle timed-out snapshot process tree: {error:?}");
                }
            })
            .await;
            return match failure {
                Ok(Err(error)) => Err(error),
                Err(_) => Err(anyhow!("Snapshot command timed out for {shell_name}")),
                Ok(Ok(_)) => unreachable!(),
            };
        }
    };

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        bail!("Snapshot command exited with status {status}: {stderr}");
    }

    decode_snapshot_process_stdout(stdout)
}

fn clean_snapshot_shell_args(
    shell_type: ShellType,
    args: Vec<String>,
    use_login_shell: bool,
) -> Vec<String> {
    if shell_type != ShellType::Cmd || args.is_empty() {
        return args;
    }
    let mut cleaned = Vec::with_capacity(args.len() + 2);
    cleaned.push(args[0].clone());
    if !use_login_shell {
        cleaned.push("/d".to_string());
    }
    cleaned.push("/v:off".to_string());
    cleaned.extend(args[1..].iter().cloned());
    cleaned
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_script_with_timeout(
    shell: &Shell,
    script: &str,
    snapshot_timeout: Duration,
    use_login_shell: bool,
    cwd: &PathUri,
    environment_variables: &HashMap<String, String>,
    environment_policy: ExecEnvPolicy,
    environment: &Environment,
    session_id: ThreadId,
) -> Result<String> {
    let runtime = environment
        .current_runtime()
        .await?
        .context("remote snapshot runtime is unavailable")?;
    let current_shell = Shell::from_environment_shell_info(runtime.info.shell)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if current_shell.shell_type != shell.shell_type || current_shell.shell_path != shell.shell_path
    {
        bail!("remote session shell changed before snapshot construction");
    }
    let args = clean_snapshot_shell_args(
        shell.shell_type,
        shell.derive_exec_args(script, use_login_shell)?,
        use_login_shell,
    );
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let deadline = tokio::time::Instant::now() + snapshot_timeout;
    run_remote_snapshot_process_before(
        runtime.exec_backend,
        ExecParams {
            process_id: format!("{session_id}-shell-snapshot-{nonce}").into(),
            argv: args,
            cwd: cwd.clone(),
            env_policy: Some(environment_policy),
            env: environment_variables.clone(),
            tty: false,
            pipe_stdin: false,
            arg0: None,
            sandbox: None,
            enforce_managed_network: false,
            managed_network: None,
        },
        deadline,
        shell.name(),
    )
    .await
}

pub(crate) async fn run_remote_snapshot_process_before(
    exec_backend: Arc<dyn ExecBackend>,
    params: ExecParams,
    deadline: tokio::time::Instant,
    shell_name: &str,
) -> Result<String> {
    // Keep the accepted remote process transaction alive after its caller is
    // dropped. Cancellation stops collection, then the same owner awaits cleanup.
    // Start keeps the original absolute deadline until its process handle is known.
    let cancellation = tokio_util::sync::CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let shell_name = shell_name.to_string();
    tokio::spawn(async move {
        let started = timeout_at(deadline, exec_backend.start(params))
            .await
            .map_err(|_| anyhow!("Snapshot command timed out for {shell_name}"))??;
        let process = started.process;
        let collect = async {
            let mut after_seq = None;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut exit_code = None;
            let mut closed = false;
            loop {
                let response = process
                    .read(
                        after_seq,
                        Some(SNAPSHOT_OUTPUT_LIMIT_BYTES.saturating_add(1)),
                        Some(if closed { 0 } else { 1_000 }),
                    )
                    .await
                    .context("Failed to read remote snapshot command output")?;
                if let Some(failure) = response.failure {
                    bail!("Remote snapshot command failed: {failure}");
                }
                if response.output_gap.is_some() {
                    bail!("Remote snapshot command output was lost");
                }
                let drained = response.chunks.is_empty();
                for chunk in response.chunks {
                    after_seq = Some(chunk.seq);
                    let bytes = chunk.chunk.into_inner();
                    let retained = match chunk.stream {
                        ExecOutputStream::Stdout | ExecOutputStream::Pty => &mut stdout,
                        ExecOutputStream::Stderr => &mut stderr,
                    };
                    if retained.len().saturating_add(bytes.len()) > SNAPSHOT_OUTPUT_LIMIT_BYTES {
                        bail!(
                            "Snapshot command output exceeded the {SNAPSHOT_OUTPUT_LIMIT_BYTES} byte per-stream limit"
                        );
                    }
                    retained.extend_from_slice(&bytes);
                }
                after_seq = response.next_seq.checked_sub(1).or(after_seq);
                exit_code = response.exit_code.or(exit_code);
                closed = response.closed;
                // Closure describes the process, not whether a bounded page
                // contains its final output. Drain through an empty closed page.
                if closed && drained {
                    break;
                }
            }
            let exit_code = exit_code.unwrap_or(-1);
            if exit_code != 0 {
                bail!(
                    "Snapshot command exited with status {exit_code}: {}",
                    String::from_utf8_lossy(&stderr)
                );
            }
            decode_snapshot_process_stdout(stdout)
        };
        let output = tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(anyhow!("Snapshot command cancelled for {shell_name}")),
            output = timeout_at(deadline, collect) => match output {
                Ok(output) => output,
                Err(_) => Err(anyhow!("Snapshot command timed out for {shell_name}")),
            },
        };
        // A collection failure can leave the remote shell running. Transfer its
        // handle before returning the original error, even on deadline expiry.
        if output.is_err() {
            finish_snapshot_cleanup_before(deadline, async move {
                if let Err(err) = process.terminate().await {
                    tracing::warn!("Failed to terminate failed remote snapshot shell: {err:?}");
                }
            })
            .await;
        }
        output
    })
    .await
    .context("Remote snapshot capture task failed")?
}

async fn finish_snapshot_cleanup_before(
    deadline: tokio::time::Instant,
    cleanup: impl Future<Output = ()> + Send + 'static,
) {
    // The task owns cleanup and its diagnostics. Dropping the join handle at
    // the deadline (or on caller cancellation) does not stop the cleanup.
    let cleanup = tokio::spawn(cleanup);
    if tokio::time::Instant::now() < deadline {
        let _ = timeout_at(deadline, cleanup).await;
    }
}

const SNAPSHOT_OUTPUT_LIMIT_BYTES: usize = 8 * 1024 * 1024;

/// Reject overflow immediately; the process owner terminates and reaps the child
/// when any reader fails, so no stopped reader can leave a blocked child alive.
async fn read_snapshot_output_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    retained: &mut Vec<u8>,
) -> std::io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let remaining = SNAPSHOT_OUTPUT_LIMIT_BYTES.saturating_sub(retained.len());
        let keep = remaining.min(read);
        retained.extend_from_slice(&buffer[..keep]);
        if keep < read {
            return Err(std::io::Error::other(format!(
                "Snapshot command output exceeded the {SNAPSHOT_OUTPUT_LIMIT_BYTES} byte per-stream limit"
            )));
        }
    }
}

/// Removes shell snapshots that either lack a matching session rollout file or
/// whose rollouts have not been updated within the retention window.
/// The active session id is exempt from cleanup.
pub async fn cleanup_stale_snapshots(
    codex_home: &AbsolutePathBuf,
    active_session_id: ThreadId,
    state_db: Option<StateDbHandle>,
) -> Result<()> {
    let snapshot_dir = codex_home.join(SNAPSHOT_DIR);

    let mut entries = match fs::read_dir(&snapshot_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    let now = SystemTime::now();
    let active_session_id = active_session_id.to_string();
    let mut live_rollout_paths = HashMap::new();

    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file() {
            continue;
        }

        let path = entry.path();

        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let Some(session_id) = snapshot_session_id_from_file_name(&file_name) else {
            remove_snapshot_file(&path).await;
            continue;
        };
        if session_id == active_session_id {
            continue;
        }

        // A positive path may spare another session/rollout lookup, but never
        // authorizes deletion. Recheck its mtime for every snapshot generation;
        // missing or newly stale paths fall through to the fresh owning lookup.
        if let Some(rollout_path) = live_rollout_paths.get(session_id) {
            let still_live = fs::metadata(rollout_path)
                .await
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| {
                    !now.duration_since(modified)
                        .ok()
                        .is_some_and(|age| age >= SNAPSHOT_RETENTION)
                });
            if still_live {
                continue;
            }
            live_rollout_paths.remove(session_id);
        }

        let rollout_path =
            find_thread_path_by_id_str(codex_home, session_id, state_db.as_deref()).await?;
        let Some(rollout_path) = rollout_path else {
            remove_snapshot_file(&path).await;
            continue;
        };

        let modified = match fs::metadata(&rollout_path).await.and_then(|m| m.modified()) {
            Ok(modified) => modified,
            Err(err) => {
                tracing::warn!(
                    "Failed to check rollout age for snapshot {}: {err:?}",
                    path.display()
                );
                continue;
            }
        };

        if now
            .duration_since(modified)
            .ok()
            .is_some_and(|age| age >= SNAPSHOT_RETENTION)
        {
            remove_snapshot_file(&path).await;
        } else if live_rollout_paths.len() < MAX_CLEANUP_LIVE_ROLLOUTS {
            live_rollout_paths.insert(session_id.to_string(), rollout_path);
        }
    }

    Ok(())
}

async fn remove_snapshot_file(path: &Path) {
    if let Err(err) = fs::remove_file(path).await {
        tracing::warn!("Failed to delete shell snapshot at {:?}: {err:?}", path);
    }
}

fn snapshot_session_id_from_file_name(file_name: &str) -> Option<&str> {
    let (stem, extension) = file_name.rsplit_once('.')?;
    match extension {
        "ps1" | "cmd" => Some(
            stem.split_once('.')
                .map_or(stem, |(session_id, _generation)| session_id),
        ),
        _ if extension.starts_with("tmp-") => Some(stem),
        _ => None,
    }
}

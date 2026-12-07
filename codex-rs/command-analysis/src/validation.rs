use crate::command_shape::CommandInvocation;

pub use codex_shell_command::validation::ValidationClassification;
pub use codex_shell_command::validation::ValidationOperation;
pub use codex_shell_command::validation::ValidationPolicyClassification;
use codex_shell_command::validation::classify_argv;
use codex_shell_command::validation::classify_powershell_script;
use codex_shell_command::validation::combine_validation_classifications;

/// Launch-time metadata, retained with the process through polling. Repository
/// trust is never deserialized from model arguments or inferred from stdout.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandValidation {
    pub execution_context: Option<ValidationExecutionContext>,
    pub declared: Option<codex_protocol::validation::ValidationCommandContext>,
    pub classification: ValidationClassification,
    // Completion bookkeeping only; never an execution/replay identity.
    compilation_check: Option<(Vec<String>, CompilationCheckScope)>,
}

/// A covering pass must preserve the literal launch owner and normalized Cargo
/// target/options selection. Locked success covers unlocked failure, not vice
/// versa: an unlocked pass does not prove the lockfile constraint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompilationCheckScope {
    pub identity: String,
    pub locked: bool,
}

impl CompilationCheckScope {
    pub fn covers(&self, earlier: &Self) -> bool {
        self.identity == earlier.identity && (self.locked || !earlier.locked)
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ValidationExecutionContext {
    pub environment_id: String,
    pub cwd: Option<std::path::PathBuf>,
    /// Exact owner-resolved argv (including any shell wrapper). Do not infer
    /// shell/argv equivalence from display text or overlapping path scopes.
    pub command: Vec<String>,
    pub environment_fingerprint: String,
}



impl CommandValidation {
    pub fn is_validation(&self) -> bool {
        matches!(
            self.classification,
            ValidationClassification::Validation { .. }
        )
    }

    pub fn is_test(&self) -> bool {
        matches!(&self.classification, ValidationClassification::Validation { leaves, .. }
            if leaves.iter().any(|leaf| leaf.operation == ValidationOperation::Test
                && leaf.mode == codex_shell_command::validation::ValidationExecutionMode::Execution))
    }

    pub fn signal(&self) -> serde_json::Value {
        let modes = match &self.classification {
            ValidationClassification::Validation { leaves, .. } => {
                leaves.iter().map(|leaf| leaf.mode).collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };
        let mut verification = false;
        let mut benchmark = false;
        if let ValidationClassification::Validation { leaves, .. } = &self.classification {
            for leaf in leaves.iter().filter(|leaf| leaf.mode.can_prove_validation()) {
                if leaf.operation == ValidationOperation::Bench
                    && leaf.mode == codex_shell_command::validation::ValidationExecutionMode::Execution
                {
                    benchmark = true;
                } else {
                    verification = true;
                }
            }
        }
        serde_json::json!({
            "qualification_verification": verification,
            "qualification_benchmark": benchmark,
            "validation": self.is_validation(),
            "tests": self.is_test(),
            "execution_modes": modes,
            "execution_context": self.execution_context,
            "compilation_scope": self.compilation_check.as_ref().and_then(|(command, scope)| {
                self.execution_context.as_ref()
                    .filter(|context| &context.command == command)
                    .map(|_| scope)
            }),
        })
    }
}




#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryRunners {
    version: u32,
    runners: Vec<codex_shell_command::validation::RepositoryRunner>,
}

type Runners = Vec<codex_shell_command::validation::RepositoryRunner>;
#[derive(Clone, Default)]
struct CachedRepositoryRunners {
    runners: Runners,
    justfile: Option<std::sync::Arc<str>>,
}
type RunnerCacheSlot = std::sync::Arc<std::sync::OnceLock<Option<CachedRepositoryRunners>>>;

#[derive(Default)]
struct RepositoryRunnerCache {
    entries:
        std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, String), RunnerCacheSlot>>,
}

impl RepositoryRunnerCache {
    fn get_or_load(
        &self,
        root: &std::path::Path,
        oid: &str,
        load: impl FnOnce() -> Option<CachedRepositoryRunners>,
    ) -> CachedRepositoryRunners {
        let key = (root.to_path_buf(), oid.to_string());
        let slot = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !entries.contains_key(&key) && entries.len() >= 64 {
                // Never evict an in-flight key: its waiters must coalesce.
                let Some(idle) = entries.iter().find_map(|(key, slot)| {
                    (std::sync::Arc::strong_count(slot) == 1).then(|| key.clone())
                }) else {
                    return CachedRepositoryRunners::default();
                };
                entries.remove(&idle);
            }
            std::sync::Arc::clone(entries.entry(key.clone()).or_default())
        };
        // Only same-key callers wait here. No process or parsing work holds
        // the global map lock. None remains retryable; Some(empty) is negative.
        let cached = slot.get_or_init(load).clone();
        if cached.is_none() {
            // Current waiters share this failed lookup too, but a later request
            // gets a fresh attempt. Never remove a replacement slot.
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entries
                .get(&key)
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &slot))
            {
                entries.remove(&key);
            }
        }
        cached.unwrap_or_default()
    }
}

pub fn repository_runners(cwd: &std::path::Path) -> Runners {
    static CACHE: std::sync::OnceLock<RepositoryRunnerCache> = std::sync::OnceLock::new();
    let Some(root) = codex_git_utils::get_git_repo_root(cwd) else {
        return Vec::new();
    };
    let Some(oid) = repository_head_oid(&root) else {
        return Vec::new();
    };
    let cached = CACHE
        .get_or_init(Default::default)
        .get_or_load(&root, &oid, || load_repository_runners(&root, &oid));
    let mut runners = cached.runners;
    if runners.is_empty() {
        return runners;
    }
    // The declarations own the root justfile, not a nearer foreign producer.
    // Explicit owner-changing Just options are separately rejected by matches.
    let root_justfile_selected = cached.justfile.is_some() && runners.iter().any(|runner| {
        runner.programs.iter().any(|program| program == "just")
    }) && cwd.ancestors().find_map(|directory| {
        let candidates = [directory.join("justfile"), directory.join(".justfile")];
        let mut existing = candidates.iter().filter(|path| path.is_file());
        let selected = existing.next()?;
        Some(existing.next().is_none() && selected == &root.join("justfile")
            && std::fs::symlink_metadata(selected).is_ok_and(|metadata| !metadata.file_type().is_symlink())
            && cached.justfile.as_ref().is_some_and(|committed|
                read_current_justfile(selected).is_some_and(|current|
                    current.replace("\r\n", "\n") == committed.replace("\r\n", "\n"))))
    }).unwrap_or(false);
    runners.retain(|runner| root_justfile_selected
        || !runner.programs.iter().any(|program| program == "just"));
    for runner in &mut runners {
        runner.path_context = Some((root.clone(), cwd.to_path_buf()));
    }
    if root_justfile_selected && cached.justfile.as_ref().is_some_and(|source| {
        // The declaration owns clippy-lane; only this exact committed body
        // proves that the undeclared clippy alias has the same script owner.
        const SHELL: &str = "set working-directory := \"codex-rs\"\nset positional-arguments\nexport JUST_SHELL := justfile_directory() / \"scripts/build/just-shell.py\"\nset shell := [\"python\", \"-c\", 'import os, runpy; runpy.run_path(os.environ[\"JUST_SHELL\"], run_name=\"__main__\")']\nset windows-shell := [\"python\", \"-c\", 'import os, runpy; runpy.run_path(os.environ[\"JUST_SHELL\"], run_name=\"__main__\")']\n";
        const BODY: &str = r#"    $forwarded_args = @($args | Select-Object -Skip 1); python "{{ justfile_directory() }}\scripts\build\rust_build_status.py" run-lane --lane auto --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going @forwarded_args; exit $LASTEXITCODE"#;
        let lines = source.lines().collect::<Vec<_>>();
        source.replace("\r\n", "\n").starts_with(SHELL)
            && lines.contains(&"rust_validation_wait_seconds := \"0\"")
            && lines.windows(5).any(|lines| !lines[0].starts_with('[')
                && lines[1] == "[windows]" && lines[2] == "clippy *args:" && lines[3] == BODY
                && !lines[4].starts_with(char::is_whitespace))
    }) {
        let script = root.join("scripts/build/rust_build_status.py").to_string_lossy().into_owned();
        let invocation = [script, "run-lane".into(), "--".into(), "cargo".into(), "clippy".into()];
        if runners.iter().any(|runner| runner.admission_runner.as_deref() == Some("rust_build_status")
            && runner.passthrough_after.as_deref() == Some("--") && runner.matches("python", &invocation))
            && let Some(mut alias) = runners.iter().find(|runner|
                runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.operations.contains(&ValidationOperation::Lint)
                    && runner.matches("just", &["clippy-lane".into()])).cloned()
        {
            alias.prefixes = vec![vec!["clippy".into()]];
            runners.push(alias);
        }
    }
    runners
}

const MAX_RUNNER_DECLARATION_BYTES: usize = 64 * 1024;

fn read_current_justfile(path: &std::path::Path) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take((MAX_RUNNER_DECLARATION_BYTES * 2 + 1) as u64)
        .read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_RUNNER_DECLARATION_BYTES * 2 { return None; }
    String::from_utf8(bytes).ok()
}

fn parse_repository_runners(bytes: &[u8]) -> Runners {
    let Ok(config) = serde_json::from_slice::<RepositoryRunners>(bytes) else {
        return Vec::new();
    };
    if config.version != 1
        || config.runners.len() > 256
        || config
            .runners
            .iter()
            .any(|runner| runner.options.values().any(|count| *count > 2))
        || config.runners.iter().any(|runner| {
            runner
                .passthrough_after
                .as_ref()
                .is_some_and(|separator| separator.is_empty() || runner.receipt_runner.is_some())
                || runner.passthrough_args.is_some_and(|skip| {
                    skip == 0 || skip > 16 || runner.receipt_runner.is_some()
                        || runner.passthrough_after.is_some()
                })
        })
    {
        return Vec::new();
    }
    config.runners
}

fn load_repository_runners(root: &std::path::Path, oid: &str) -> Option<CachedRepositoryRunners> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    load_repository_runner_batch(root, oid, deadline, true)
}

fn load_repository_runner_batch(
    root: &std::path::Path,
    oid: &str,
    deadline: std::time::Instant,
    read_justfile_body: bool,
) -> Option<CachedRepositoryRunners> {
    // Batch mode distinguishes immutable absence (a successful "missing"
    // response) from execution failures, without a second Git invocation on
    // the ordinary path.
    let justfile_command = if read_justfile_body { "contents" } else { "info" };
    let object = format!("{oid}:.codex/test-runners.json");
    let justfile_object = format!("{oid}:justfile");
    let mut command = std::process::Command::new(codex_git_utils::git_executable());
    command
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch-command"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    let (bytes, truncated) = match bounded_runner_lookup(
        command,
        format!("info {oid}\ncontents {object}\n{justfile_command} {justfile_object}\n").as_bytes(),
        deadline,
    )? {
        RunnerLookupOutput::Complete(bytes) => (bytes, false),
        RunnerLookupOutput::Truncated(bytes) => (bytes, true),
    };
    // First prove the commit exists. A missing/corrupt commit object is a
    // retryable lookup failure, not proof that its optional declaration is absent.
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&bytes[..newline]).ok()?;
    let fields = header.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 3 || fields[0] != oid || fields[1] != "commit" {
        return None;
    }
    // `info` proves the commit's type/existence without transferring its body.
    // Commit messages have no relationship to the declaration's size limit.
    fields[2].parse::<usize>().ok()?;
    let bytes = bytes.get(newline + 1..)?;
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&bytes[..newline]).ok()?;
    if header == format!("{object} missing") {
        // The complete commit and missing-object headers precede the
        // unrelated Justfile response. Bounding that later body does not
        // invalidate the immutable absence already reported by Git.
        return Some(CachedRepositoryRunners::default());
    }
    let fields = header.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 3 || !fields[0].bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let size = fields[2].parse::<usize>().ok()?;
    // A valid object header proves an immutable invalid declaration even when
    // the bounded reader intentionally kills Git before the body completes.
    if size > MAX_RUNNER_DECLARATION_BYTES {
        return Some(CachedRepositoryRunners::default());
    }
    if truncated {
        // A capped read cannot authenticate a runner declaration. Re-read it
        // from the same commit, asking Git for only the Justfile header.
        return if read_justfile_body {
            load_repository_runner_batch(root, oid, deadline, false)
        } else {
            None
        };
    }
    if fields[1] != "blob" {
        return Some(CachedRepositoryRunners::default());
    }
    let body = bytes.get(newline + 1..)?;
    if body.get(size) != Some(&b'\n') {
        return None;
    }
    let runners = parse_repository_runners(&body[..size]);
    let bytes = body.get(size + 1..)?;
    let newline = bytes.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&bytes[..newline]).ok()?;
    let justfile = if header == format!("{justfile_object} missing") {
        None
    } else {
        let fields = header.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 3 || !fields[0].bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let size = fields[2].parse::<usize>().ok()?;
        let body = bytes.get(newline + 1..)?;
        if !read_justfile_body && !body.is_empty() {
            return None;
        }
        let full_body = || size.checked_add(1) == Some(body.len()) && body.last() == Some(&b'\n');
        match fields[1] {
            "blob" if size > MAX_RUNNER_DECLARATION_BYTES => {
                return Some(CachedRepositoryRunners { runners, justfile: None });
            }
            "blob" if read_justfile_body && full_body() => {
                std::str::from_utf8(&body[..size]).ok().map(std::sync::Arc::from)
            }
            // A directory or gitlink cannot authenticate a Justfile alias,
            // but says nothing about independently declared runners.
            "tree" | "commit" if !read_justfile_body || full_body() => None,
            _ => return None,
        }
    };
    Some(CachedRepositoryRunners { runners, justfile })
}

enum RunnerLookupOutput {
    Complete(Vec<u8>),
    Truncated(Vec<u8>),
}

/// Runs only Git plumbing (no hooks, filters or shell). The owning blocking
/// worker retains/reaps the child even if its async caller is cancelled.
fn bounded_runner_lookup(
    mut command: std::process::Command,
    input: &[u8],
    deadline: std::time::Instant,
) -> Option<RunnerLookupOutput> {
    use std::io::Read;
    use std::io::Write;
    use std::process::Stdio;
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    if std::time::Instant::now() >= deadline {
        return None;
    }
    std::thread::scope(|scope| {
        let mut child = ChildGuard(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?,
        );
        child.0.stdin.take()?.write_all(input).ok()?;
        let stdout = child.0.stdout.take()?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        // Commit metadata is one header; declaration and producer are bounded.
        let limit = MAX_RUNNER_DECLARATION_BYTES * 2 + 1024;
        scope.spawn(move || {
            let mut bytes = Vec::new();
            let result = stdout
                .take((limit + 1) as u64)
                .read_to_end(&mut bytes)
                .map(|_| bytes);
            let _ = tx.send(result);
        });
        let bytes = rx
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
            .ok()?
            .ok()?;
        if std::time::Instant::now() >= deadline {
            return None;
        }
        if bytes.len() > limit {
            return Some(RunnerLookupOutput::Truncated(bytes));
        }
        loop {
            let status = child.0.try_wait().ok()?;
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            if let Some(status) = status {
                return status.success().then_some(RunnerLookupOutput::Complete(bytes));
            }
            std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
        }
        // ChildGuard drops before the scope joins its reader, also on timeout.
    })
}

fn repository_head_oid(root: &std::path::Path) -> Option<String> {
    let root = codex_utils_absolute_path::AbsolutePathBuf::try_from(root).ok()?;
    let (git_dir, common_dir) = crate::git_dirs::resolve_git_directories(&root)?;
    let mut value = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    // HEAD often contains a stable symbolic ref across commits. Read its target,
    // including packed refs and linked-worktree common dirs, on every lookup.
    for _ in 0..8 {
        let Some(reference) = value.trim().strip_prefix("ref:").map(str::trim) else {
            let oid = value.trim();
            return ((oid.len() == 40 || oid.len() == 64)
                && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then(|| oid.to_string());
        };
        if let Ok(next) = std::fs::read_to_string(common_dir.join(reference)) {
            value = next;
            continue;
        }
        if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs"))
            && let Some(oid) = packed.lines().find_map(|line| {
                let (oid, name) = line.split_once(' ')?;
                (name == reference).then(|| oid.to_string())
            })
        {
            value = oid;
            continue;
        }
        // Unborn branches and alternate ref storage (e.g. reftable) remain
        // Git-owned. Ordinary loose/packed refs need no subprocess here.
        let mut command = std::process::Command::new(codex_git_utils::git_executable());
        command
            .arg("-C")
            .arg(root.as_path())
            .args(["rev-parse", "--verify", "HEAD"]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let RunnerLookupOutput::Complete(bytes) = bounded_runner_lookup(command, &[], deadline)?
        else {
            return None;
        };
        value = String::from_utf8(bytes).ok()?;
    }
    None
}

fn classify_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> ValidationClassification {
    use codex_shell_command::validation as commands;
    match invocation {
        CommandInvocation::Argv { program, args } => {
            commands::classify_argv_with_runners(program, args, runners)
        }
        CommandInvocation::Script(script) => {
            commands::classify_script_with_runners(script, runners)
        }
        CommandInvocation::PowerShellScript(script) => {
            commands::classify_powershell_script_with_runners(script, runners)
        }
    }
}


pub async fn resolve_command_validation_with_shell(
    invocation: &CommandInvocation,
    shell_type: Option<codex_shell_command::shell_detect::ShellType>,
    cwd: Option<&std::path::Path>,
    declared: Option<codex_protocol::validation::ValidationCommandContext>,
) -> Result<Option<CommandValidation>, tokio::task::JoinError> {
    resolve_command_launch_analysis_with_shell(invocation, shell_type, cwd, declared)
        .await
        .map(|(validation, _)| validation)
}

/// Keep native syntax work on the analysis worker, including observation policy.
/// Argument decoding and Code Mode preflight must remain structural only.
pub async fn resolve_command_launch_analysis_with_shell(
    invocation: &CommandInvocation,
    shell_type: Option<codex_shell_command::shell_detect::ShellType>,
    cwd: Option<&std::path::Path>,
    declared: Option<codex_protocol::validation::ValidationCommandContext>,
) -> Result<(Option<CommandValidation>, bool), tokio::task::JoinError> {
    let invocation = match invocation {
        CommandInvocation::Script(script)
            if shell_type == Some(codex_shell_command::shell_detect::ShellType::PowerShell) =>
        {
            CommandInvocation::PowerShellScript(script.clone())
        }
        _ => invocation.clone(),
    };
    let cwd = cwd.map(std::path::Path::to_path_buf);
    crate::run_blocking_command_analysis(move || {
        let runners = cwd.as_deref().map(repository_runners).unwrap_or_default();
        let argv = match &invocation {
            CommandInvocation::Argv { program, args } => Some(
                std::iter::once(program.clone())
                    .chain(args.iter().cloned())
                    .collect::<Vec<_>>(),
            ),
            CommandInvocation::Script(script) => {
                codex_shell_command::validation::standalone_argv(script)
            }
            CommandInvocation::PowerShellScript(script) => {
                codex_shell_command::validation::standalone_powershell_argv(script).or_else(|| {
                    // Canonical numeric --set values are not direct-execution
                    // proof. Admit them for receipts only through an exact,
                    // committed just runner's constrained variable grammar.
                    let argv =
                        codex_shell_command::powershell::standalone_powershell_inspection_argv(
                            script,
                        )?;
                    let (program, args) = argv.split_first()?;
                    (matches!(program.as_str(), "just" | "just.exe")
                        && runners.iter().any(|runner| {
                            !runner.just_numeric_variables.is_empty()
                                && runner.matches(program, args)
                        }))
                    .then_some(argv)
                })
            }
        };
        // Classification and receipt matching must describe the same literal
        // PowerShell argv; POSIX shlex removes unquoted Windows backslashes.
        let classification = if matches!(invocation, CommandInvocation::PowerShellScript(_))
            && let Some((program, args)) = argv.as_ref().and_then(|argv| argv.split_first())
        {
            codex_shell_command::validation::classify_argv_with_runners(program, args, &runners)
        } else {
            classify_with_runners(&invocation, &runners)
        };
        let long_running = matches!(classification, ValidationClassification::Validation { .. })
            || prefers_long_observation_wait(&invocation);
        // Reuse the authoritative policy/selection owner, but admit coverage
        // only for direct Cargo and authenticated managed entrypoints.
        // Shells, arbitrary wrappers and other flag changes keep exact keys.
        let compilation_check = if let CommandInvocation::Argv { program, args } = &invocation {
            let binary = program.rsplit(['/', '\\']).next().unwrap_or(program)
                .to_ascii_lowercase();
            let binary = binary.strip_suffix(".exe").unwrap_or(&binary);
            let managed_lane = codex_shell_command::validation::is_python_launcher(binary)
                && runners.iter().any(|runner| runner.matches(program, args)
                    && runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.passthrough_after.as_deref() == Some("--"));
            let supported = binary == "cargo" || managed_lane || binary == "just"
                && args.first().is_some_and(|arg| arg == "check-lane")
                && runners.iter().any(|runner| runner.matches(program, args)
                    && runner.admission_runner.as_deref() == Some("rust_build_status")
                    && runner.operations.contains(&ValidationOperation::Check));
            if supported
                && let (ValidationPolicyClassification::TargetedCompilation, selection) =
                    analyze_policy_with_runners(&invocation, &runners)
            {
                let command = std::iter::once(program.clone()).chain(args.iter().cloned())
                    .collect::<Vec<_>>();
                compilation_completion_args(args, managed_lane).and_then(|(args, locked)| {
                    let launch = std::iter::once(program.clone()).chain(args).collect::<Vec<_>>();
                    serde_json::to_string(&(launch, compilation_source_selection(&selection))).ok()
                        .map(|identity| (command, CompilationCheckScope { identity, locked }))
                })
            } else { None }
        } else { None };
        let validation = (declared.is_some()
            || matches!(classification, ValidationClassification::Validation { .. }))
        .then_some(CommandValidation {
            execution_context: None,
            declared,
            classification,
            compilation_check,
        });
        (validation, long_running)
    })
    .await
}


// Receipt destinations do not change the compilation obligation. Only the
// authenticated run-lane prefix may omit them; Cargo operands stay literal.
fn compilation_completion_args(args: &[String], managed_lane: bool) -> Option<(Vec<String>, bool)> {
    let separator = if managed_lane { args.iter().position(|arg| arg == "--")? } else { 0 };
    let mut launch = Vec::new();
    let mut locked = false;
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if managed_lane && index < separator {
            if arg == "--timing-json" {
                if index + 1 >= separator { return None; }
                index += 2;
                continue;
            }
            if arg.starts_with("--timing-json=") {
                index += 1;
                continue;
            }
        }
        if (!managed_lane || index > separator) && arg == "--locked" {
            locked = true;
        } else {
            launch.push(arg.clone());
        }
        index += 1;
    }
    Some((launch, locked))
}

/// A successful opaque classification is not an analysis worker failure.
pub async fn analyze_validation_policy_with_shell(
    invocation: &CommandInvocation,
    shell_type: Option<codex_shell_command::shell_detect::ShellType>,
    cwd: Option<&std::path::Path>,
) -> Result<(ValidationPolicyClassification, String), tokio::task::JoinError> {
    let invocation = match invocation {
        CommandInvocation::Script(script)
            if shell_type == Some(codex_shell_command::shell_detect::ShellType::PowerShell) =>
        {
            CommandInvocation::PowerShellScript(script.clone())
        }
        _ => invocation.clone(),
    };
    let cwd = cwd.map(std::path::Path::to_path_buf);
    crate::run_blocking_command_analysis(move || {
        let load_runners = || cwd.as_deref().map(repository_runners).unwrap_or_default();
        if let CommandInvocation::Script(script) = &invocation
            && shell_type == Some(codex_shell_command::shell_detect::ShellType::Cmd)
        {
            // CMD quoting and separators are not POSIX shell syntax. Route
            // selected-shell scripts through the same policy as literal cmd argv.
            return codex_shell_command::validation::analyze_validation_policy_argv_with_runner_lookup(
                "cmd",
                &["/c".to_owned(), script.clone()],
                load_runners,
            );
        }
        analyze_policy_with_runner_lookup(&invocation, load_runners)
    })
    .await
}

/// Check a direct process owner's final argv before reserving or spawning it.
/// Process observation and permission checks remain the caller's responsibility.
pub async fn full_dot_five_argv_refusal(
    command: &[String],
    cwd: Option<&std::path::Path>,
) -> Result<Option<&'static str>, tokio::task::JoinError> {
    let Some((program, args)) = command.split_first() else { return Ok(None); };
    let invocation = CommandInvocation::Argv { program: program.clone(), args: args.to_vec() };
    analyze_validation_policy_with_shell(&invocation, None, cwd)
        .await
        .map(|(class, _)| class.full_dot_five_refusal())
}

pub fn classify_validation_policy(
    invocation: &CommandInvocation,
) -> ValidationPolicyClassification {
    classify_policy_with_runners(invocation, &[])
}

fn classify_policy_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> ValidationPolicyClassification {
    analyze_policy_with_runners(invocation, runners).0
}

fn analyze_policy_with_runners(
    invocation: &CommandInvocation,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> (ValidationPolicyClassification, String) {
    analyze_policy_with_runner_lookup(invocation, || runners)
}

fn analyze_policy_with_runner_lookup<R: AsRef<[codex_shell_command::validation::RepositoryRunner]>>(
    invocation: &CommandInvocation,
    load_runners: impl FnOnce() -> R,
) -> (ValidationPolicyClassification, String) {
    use codex_shell_command::validation as commands;
    match invocation {
        CommandInvocation::Argv { program, args } => {
            commands::analyze_validation_policy_argv_with_runner_lookup(program, args, load_runners)
        }
        CommandInvocation::Script(script) => {
            commands::analyze_validation_policy_script_with_runner_lookup(script, false, load_runners)
        }
        CommandInvocation::PowerShellScript(script) => {
            commands::analyze_validation_policy_script_with_runner_lookup(script, true, load_runners)
        }
    }
}

pub fn classify_validation(invocation: &CommandInvocation) -> ValidationClassification {
    match invocation {
        CommandInvocation::Argv { program, args } => classify_argv(program, args),
        CommandInvocation::Script(script) => {
            codex_shell_command::validation::classify_script(script)
        }
        CommandInvocation::PowerShellScript(script) => classify_powershell_script(script),
    }
}

pub fn classify_validation_script(script: &str) -> ValidationClassification {
    codex_shell_command::validation::classify_script(script)
}

/// Observation policy, not evidence that tests executed. Build and discovery
/// commands can compile for minutes without proving a validation contract.
pub fn prefers_long_observation_wait(invocation: &CommandInvocation) -> bool {
    if matches!(
        classify_validation(invocation),
        ValidationClassification::Validation { .. }
    ) {
        return true;
    }
    match invocation {
        CommandInvocation::Argv { program, args } => {
            codex_shell_command::validation::is_build_or_discovery(program, args)
        }
        CommandInvocation::Script(script) | CommandInvocation::PowerShellScript(script) => {
            codex_shell_command::validation::script_prefers_long_observation_wait(script)
        }
    }
}




pub fn classify_validation_invocations(
    invocations: &[CommandInvocation],
) -> ValidationClassification {
    combine_validation_classifications(invocations.iter().map(classify_validation))
}

fn literal_program_name(program: &str) -> Option<&str> {
    let name = program.rsplit(['/', '\\']).next()?;
    Some(match name.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("exe") => stem,
        _ => name,
    })
}

/// Literal launch lowering for named compiler operands. This is not a claim
/// that arbitrary project or transitive compiler inputs have been discovered.
fn literal_compilation_launch(
    command: &[String],
    depth: usize,
    context: &mut Vec<Vec<String>>,
) -> Option<Vec<String>> {
    if depth > 8 { return None; }
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?.to_ascii_lowercase();
    let child = match binary.as_str() {
        "pwsh" | "powershell" => codex_shell_command::powershell::extract_powershell_command(command)
            .and_then(|(_, script)| codex_shell_command::validation::standalone_powershell_argv(script))?,
        "sh" | "bash" => codex_shell_command::bash::extract_bash_command(command)
            .and_then(|(_, script)| codex_shell_command::validation::standalone_argv(script))?,
        "env" | "command" | "time" | "exec" | "rustup" => {
            let codex_shell_command::validation::ExecutionWrapper::Child(index) =
                codex_shell_command::validation::decode_execution_wrapper(&binary, args) else { return None; };
            let wrapper = &args[..index];
            if binary == "rustup" {
                // The decoded prefix ends with the selected toolchain and an
                // optional separator. Rustup's display flags are not inputs.
                let toolchain = wrapper.last().filter(|arg| *arg != "--")
                    .or_else(|| wrapper.iter().rev().nth(1))?;
                context.push(vec![binary, toolchain.clone()]);
            } else if matches!(binary.as_str(), "env" | "command" | "exec")
                && !wrapper.is_empty()
                && !(wrapper.len() == 1 && wrapper[0] == "--")
            {
                context.push(std::iter::once(binary).chain(wrapper.iter().cloned()).collect());
            }
            args[index..].to_vec()
        }
        _ => return Some(command.to_vec()),
    };
    literal_compilation_launch(&child, depth + 1, context)
}

/// Extra input identity for a single statically decoded compiler launch.
/// This does not grant admission or authorize a retry of opaque shell text.
pub fn compilation_wrapper_context(command: &[String]) -> Vec<Vec<String>> {
    let mut context = Vec::new();
    if literal_compilation_launch(command, 0, &mut context).is_none() {
        context.clear();
    }
    context
}

pub fn explicit_compilation_inputs(selection: &str, launch_command: &[String]) -> Option<Vec<std::path::PathBuf>> {
    let commands = serde_json::from_str::<Vec<Vec<String>>>(selection).ok()?;
    let [command] = commands.as_slice() else { return None; };
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?;
    let actual = literal_compilation_launch(launch_command, 0, &mut Vec::new())?;
    let (actual_program, actual_args) = actual.split_first()?;
    if !literal_program_name(actual_program)?.eq_ignore_ascii_case(binary)
        || actual_args != args { return None; }
    let paths = if binary == "node" {
        match args {
            [flag, path] if matches!(flag.as_str(), "--check" | "-c") => std::slice::from_ref(path),
            _ => return None,
        }
    } else if codex_shell_command::validation::is_python_launcher(&binary.to_ascii_lowercase()) {
        let (module, tail) = codex_shell_command::validation::python_module(args)?;
        if module != "py_compile" { return None; }
        tail
    } else if matches!(binary, "tsc" | "vue-tsc" | "javac" | "deno") {
        let args = if binary == "deno" {
            if args.first().is_none_or(|arg| arg != "check") { return None; }
            &args[1..]
        } else { args };
        let mut files = Vec::new();
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            if binary == "javac" && matches!(arg.as_str(), "-d" | "-encoding" | "--release" | "-source" | "-target") {
                index += 1; args.get(index)?;
            } else if matches!(arg.as_str(), "--noEmit" | "--strict" | "--skipLibCheck" | "--allowJs" | "-Werror" | "-nowarn" | "-parameters" | "-g") {
            } else if !arg.starts_with('-') && !arg.contains("://")
                && (if binary == "javac" { arg.ends_with(".java") } else {
                    [".ts", ".tsx", ".js", ".jsx", ".vue"].iter().any(|extension| arg.ends_with(extension))
                }) {
                files.push(std::path::PathBuf::from(arg));
            } else { return None; }
            index += 1;
        }
        return (!files.is_empty() && files.iter().all(|path|
            !path.to_string_lossy().contains(['*', '?', '[', ']', '$', '`']))).then_some(files);
    } else { return None; };
    if paths.is_empty() || paths.len() > 256 || paths.iter().any(|path|
        path.is_empty() || path.starts_with('-') || path.contains(['*', '?', '[', ']', '$', '`'])) {
        return None;
    }
    Some(paths.iter().map(std::path::PathBuf::from).collect())
}

pub fn compilation_cargo_cwd(command: &[String], cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let command = literal_compilation_launch(command, 0, &mut Vec::new())?;
    let (program, args) = command.split_first()?;
    let binary = literal_program_name(program)?.to_ascii_lowercase();
    // A Cargo directory override changes both project identity and the meaning
    // of relative flags. This proof covers the launch cwd only; decline reuse
    // if the direct or managed invocation might override it.
    if args.iter().any(|argument| argument.starts_with("-C") || argument == "--directory"
        || argument.starts_with("--directory="))
    {
        return None;
    }
    if binary == "cargo" { return Some(cwd.to_path_buf()); }
    let runners = repository_runners(cwd);
    let owner = runners.iter().find(|runner| runner.admission_runner.as_deref() == Some("rust_build_status")
        && runner.matches(program, args))?;
    let root = &owner.path_context.as_ref()?.0;
    if binary == "just" {
        let source = read_current_justfile(&root.join("justfile"))?;
        let setting = source.lines().find_map(|line| line.strip_prefix("set working-directory := "))?;
        let directory = serde_json::from_str::<String>(setting).ok()?;
        Some(root.join(directory))
    } else if matches!(binary.as_str(), "python" | "python3" | "py") {
        // The authenticated run-lane owner guards Cargo children to this
        // checkout's Cargo workspace before starting the compiler.
        Some(root.join("codex-rs"))
    } else { None }
}

/// Distinct target/options inputs get their own first admission. Canonicalize
/// known option spellings and sets without losing Cargo precedence or rewriting
/// delegated arguments. Unknown option arity keeps the entire leaf literal.
pub fn compilation_source_selection(selection: &str) -> String {
    let Ok(mut commands) = serde_json::from_str::<Vec<Vec<String>>>(selection) else {
        return selection.to_owned();
    };
    for command in &mut commands {
        if command.first().is_some_and(|program| program == "cargo")
            && let Some(canonical) = canonical_cargo_source_selection(command)
        {
            *command = canonical;
        }
    }
    serde_json::to_string(&commands).unwrap_or_else(|_| selection.to_owned())
}

fn canonical_cargo_source_selection(command: &[String]) -> Option<Vec<String>> {
    let mut groups = Vec::<Vec<String>>::new();
    let mut features = std::collections::BTreeSet::new();
    // Rustup's leading +toolchain is a compilation input, not an opaque
    // option. Keep it exact without disabling normalization of Cargo flags.
    let toolchain = command.get(1).filter(|arg| arg.starts_with('+') && arg.len() > 1);
    let mut index = if toolchain.is_some() { 2 } else { 1 };
    while let Some(arg) = command.get(index) {
        if arg == "--" {
            break;
        }
        let (flag, inline) = if let Some(value) = arg.strip_prefix("-F").filter(|v| !v.is_empty()) {
            ("--features", Some(value.strip_prefix('=').unwrap_or(value)))
        } else if let Some(value) = arg.strip_prefix("-p").filter(|v| !v.is_empty()) {
            ("--package", Some(value.strip_prefix('=').unwrap_or(value)))
        } else if let Some(value) = arg.strip_prefix("-j").filter(|v| !v.is_empty()) {
            ("--jobs", Some(value.strip_prefix('=').unwrap_or(value)))
        } else {
            let (flag, value) = arg.split_once('=').map_or((arg.as_str(), None), |(flag, value)| {
                (flag, Some(value))
            });
            let flag = match flag {
                "-p" => "--package",
                "-F" => "--features",
                "-j" => "--jobs",
                other => other,
            };
            (flag, value)
        };
        index += 1;
        match flag {
            "--color" | "--message-format" | "--jobs" | "--target-dir" | "--package"
            | "--features" | "--manifest-path" | "--target" | "--profile" | "--config"
            | "--bin" | "--example" | "--test" | "--bench" => {
                let value = if let Some(value) = inline {
                    value
                } else {
                    let value = command.get(index)?.as_str();
                    if value == "--" {
                        return None;
                    }
                    index += 1;
                    value
                };
                match flag {
                    "--color" | "--message-format" | "--jobs" | "--target-dir" => {}
                    "--features" => features.extend(
                        value.split([',', ' ']).filter(|feature| !feature.is_empty()),
                    ),
                    _ => groups.push(vec![flag.to_owned(), value.to_owned()]),
                }
            }
            // Do not let a malformed value on a switch reserve the same
            // unchanged-input key as a valid command without that switch.
            "--quiet" | "-q" | "--verbose" | "--keep-going" | "--future-incompat-report"
            | "--locked" | "--offline" | "--frozen" if inline.is_none() => {}
            "--timings" => {}
            flag if inline.is_none() && flag.strip_prefix('-').is_some_and(|flags| {
                !flags.is_empty() && flags.bytes().all(|flag| flag == b'v')
            }) => {}
            "-r" if inline.is_none() => groups.push(vec!["--release".to_owned()]),
            "check" | "--release" | "--lib" | "--bins" | "--examples" | "--tests"
            | "--benches" | "--all-targets" | "--all-features" | "--no-default-features"
                if inline.is_none() =>
            {
                groups.push(vec![arg.clone()]);
            }
            _ => return None,
        }
    }
    if !features.is_empty() {
        groups.push(vec![
            "--features".to_owned(),
            features.into_iter().collect::<Vec<_>>().join(","),
        ]);
    }
    // Stable by flag: multiple --config values merge left to right; any
    // other repeated value option keeps its original order too. Package
    // selectors are a set, so their existing order-independent key is safe.
    groups.sort_by(|left, right| {
        left[0].cmp(&right[0]).then_with(|| {
            if left[0] == "--package" {
                left[1].cmp(&right[1])
            } else {
                std::cmp::Ordering::Equal
            }
        })
    });
    Some(
        std::iter::once("cargo".to_owned())
            .chain(toolchain.cloned())
            .chain(groups.into_iter().flatten())
            .chain(command[index..].iter().cloned())
            .collect(),
    )
}

#[cfg(test)]
mod audit_observation_policy_tests {
    use super::*;

    #[test]
    fn runner_cache_evicts_only_one_idle_entry_at_capacity() {
        let cache = RepositoryRunnerCache::default();
        let root = std::path::Path::new("checkout");
        for index in 0..64 {
            cache.get_or_load(root, &index.to_string(), || {
                Some(CachedRepositoryRunners::default())
            });
        }

        let in_flight = {
            let entries = cache.entries.lock().expect("runner cache");
            std::sync::Arc::clone(&entries[&(root.to_path_buf(), "0".to_owned())])
        };
        cache.get_or_load(root, "new", || Some(CachedRepositoryRunners::default()));
        let entries = cache.entries.lock().expect("runner cache");
        assert_eq!(entries.len(), 64);
        assert!(entries.contains_key(&(root.to_path_buf(), "new".to_owned())));
        assert!(std::sync::Arc::ptr_eq(
            &entries[&(root.to_path_buf(), "0".to_owned())],
            &in_flight
        ));
    }

    #[test]
    fn runner_cache_does_not_evict_when_every_entry_is_in_use() {
        let cache = RepositoryRunnerCache::default();
        let root = std::path::Path::new("checkout");
        for index in 0..64 {
            cache.get_or_load(root, &index.to_string(), || {
                Some(CachedRepositoryRunners::default())
            });
        }
        let _in_flight = cache
            .entries
            .lock()
            .expect("runner cache")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        cache.get_or_load(root, "new", || panic!("all slots are in use"));
        let entries = cache.entries.lock().expect("runner cache");
        assert_eq!(entries.len(), 64);
        assert!(!entries.contains_key(&(root.to_path_buf(), "new".to_owned())));
    }
}

//! Commit-bound repository runner discovery, caching and Justfile authentication.

use super::ValidationOperation;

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
        // The declaration owns clippy-lane; the exact committed header and
        // recipe must also bind the undeclared clippy entrypoint to that owner.
        const SETTINGS: &str = "set working-directory := \"codex-rs\"\nset positional-arguments\n";
        const ROOT_BINDING: &str = "export KD4_JUST_ROOT := justfile_directory()\n";
        const SHELL: &str = "export JUST_SHELL := justfile_directory() / \"scripts/build/just-shell.py\"\nset shell := [\"python\", \"-c\", 'import os, runpy; runpy.run_path(os.environ[\"JUST_SHELL\"], run_name=\"__main__\")']\nset windows-shell := [\"python\", \"-c\", 'import os, runpy; runpy.run_path(os.environ[\"JUST_SHELL\"], run_name=\"__main__\")']\n";
        const BODY: &str = r#"    $forwarded_args = @($args | Select-Object -Skip 1); python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane auto --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going @forwarded_args; exit $LASTEXITCODE"#;
        const LITERAL_ROOT_BODY: &str = r#"    $forwarded_args = @($args | Select-Object -Skip 1); python "{{ justfile_directory() }}\scripts\build\rust_build_status.py" run-lane --lane auto --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- cargo clippy --keep-going @forwarded_args; exit $LASTEXITCODE"#;
        let source = source.replace("\r\n", "\n");
        let Some(settings) = source.strip_prefix(SETTINGS) else { return false; };
        let (settings, body) = settings.strip_prefix(ROOT_BINDING)
            .map_or((settings, LITERAL_ROOT_BODY), |settings| (settings, BODY));
        let lines = source.lines().collect::<Vec<_>>();
        settings.starts_with(SHELL)
            && lines.contains(&"rust_validation_wait_seconds := \"0\"")
            && lines.windows(5).any(|lines| !lines[0].starts_with('[')
                && lines[1] == "[windows]" && lines[2] == "clippy *args:" && lines[3] == body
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

pub(super) fn read_current_justfile(path: &std::path::Path) -> Option<String> {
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

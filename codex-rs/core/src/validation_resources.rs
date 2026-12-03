//! Execution resources that are not isolated by Cargo target lanes.
//!
//! Admitted Python tests may use fixed cwd-relative fixtures, and pytest
//! invocations can share a cache across different working directories. The
//! process owner, not the tool-response observer, holds these leases. This
//! does not protect arbitrary external fixture paths or shared `--basetemp`.

use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use sha2::Digest;
use sha2::Sha256;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);
// Bounds queued and live blocking workers, including calls with a stalled
// filesystem operation whose observers have timed out or been cancelled.
static ADMISSION_WORKERS: Semaphore = Semaphore::const_new(8);
const ADMISSION_TIMED_OUT: &str =
    "Python test resource admission timed out; this validation did not run";
const LOCK_NAMESPACE: &str = "codex-python-test-resources-v2";

#[derive(Debug)]
pub(crate) struct ValidationResourceLease {
    _files: Vec<File>,
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        // A queued task can be aborted; a running syscall cannot.
        self.0.abort();
    }
}

pub(crate) async fn acquire_python_test_resource(
    command: &[String],
    cwd: &Path,
    prepared_launch: Option<(&[String], &HashMap<String, String>)>,
) -> Result<Option<ValidationResourceLease>, String> {
    let Some((program, args)) = command.split_first() else {
        return Ok(None);
    };
    // Reuse the admitted shell/wrapper traversal, rather than treating every
    // Python invocation as a test. Program names in its leaves are normalized.
    let (policy, selection) =
        codex_shell_command::validation::analyze_validation_policy_argv_with_runners(
            program, args, &[],
        );
    if !policy.is_validation() {
        return Ok(None);
    }
    let leaves = serde_json::from_str::<Vec<Vec<String>>>(&selection)
        .map_err(|error| format!("invalid Python test resource selection: {error}"))?;
    let mut is_pytest = false;
    let mut is_unittest = false;
    for leaf in &leaves {
        if let Some((program, args)) = leaf.split_first() {
            is_pytest |= program == "pytest";
            if (program == "py" || program.starts_with("python"))
                && let Some((module, _)) = codex_shell_command::validation::python_module(args)
            {
                is_pytest |= module == "pytest";
                is_unittest |= module == "unittest";
            }
        }
    }
    if !is_pytest && !is_unittest {
        return Ok(None);
    }
    if !codex_shell_command::validation::validation_resource_cwd_is_unambiguous(program, args) {
        return Err("Python test resource cwd is ambiguous inside this shell/wrapper command. Use the tool's workdir with direct argv or a single test command; this validation did not run.".to_owned());
    }

    let default_cache_candidate =
        is_pytest && prepared_launch.is_some_and(|(argv, env)| default_pytest_invocation(argv, env));
    let deadline = Instant::now() + ADMISSION_TIMEOUT;
    let capacity = tokio::time::timeout_at(deadline, ADMISSION_WORKERS.acquire())
        .await
        .map_err(|_| ADMISSION_TIMED_OUT.to_owned())?
        .map_err(|_| "Python test resource admission unavailable; this validation did not run".to_owned())?;
    if Instant::now() >= deadline {
        return Err(ADMISSION_TIMED_OUT.to_owned());
    }
    let cwd = cwd.to_path_buf();
    let cancelled = CancellationToken::new();
    let worker_cancelled = cancelled.clone();
    let _cancel_worker = cancelled.drop_guard();
    let acquisition = tokio::task::spawn_blocking(move || {
        // Only the actual worker, not the waiter, may release this capacity.
        let _capacity = capacity;
        let check_deadline = || {
            if worker_cancelled.is_cancelled() || Instant::now() >= deadline {
                return Err(ADMISSION_TIMED_OUT.to_owned());
            }
            Ok(())
        };
        check_deadline()?;
        let canonical_cwd = dunce::canonicalize(&cwd)
            .map_err(|error| format!("cannot identify Python test resource: {error}"))?;
        check_deadline()?;
        let directory = coordination_directory(&check_deadline)?;
        check_deadline()?;
        let mut files = Vec::with_capacity(3);
        if is_pytest {
            let cache = if default_cache_candidate && cwd == canonical_cwd {
                // An alias could give pytest a different ancestor search
                // path than our canonical fixture directory.
                default_pytest_cache(&canonical_cwd, &check_deadline)?
            } else {
                None
            };
            // A scoped invocation shares the broad lock but exclusively owns
            // its actual cache. Anything we cannot qualify takes the broad
            // lock exclusively: do not guess plugin/launcher/config options.
            files.push(try_resource_lock(
                &directory,
                "pytest-cache.lock",
                "pytest caches",
                cache.is_some(),
                &check_deadline,
            )?);
            if let Some(cache) = cache {
                files.push(try_resource_lock(
                    &directory,
                    &format!("pytest-cache-{}.lock", native_path_key(&cache)),
                    &format!("pytest cache at {}", cache.display()),
                    false,
                    &check_deadline,
                )?);
            }
        }
        let name = format!("cwd-{}.lock", native_path_key(&canonical_cwd));
        files.push(try_resource_lock(
            &directory,
            &name,
            &format!("test fixtures at {}", canonical_cwd.display()),
            false,
            &check_deadline,
        )?);
        check_deadline()?;
        Ok(Some(ValidationResourceLease { _files: files }))
    });
    let _abort_queued_worker = AbortOnDrop(acquisition.abort_handle());
    tokio::time::timeout_at(deadline, acquisition).await
        .map_err(|_| ADMISSION_TIMED_OUT.to_owned())?
        .map_err(|error| format!("Python test resource admission failed: {error}; this validation did not run"))?
}

fn try_resource_lock(
    directory: &Path,
    name: &str,
    resource: &str,
    shared: bool,
    check_deadline: &impl Fn() -> Result<(), String>,
) -> Result<File, String> {
    check_deadline()?;
    // The namespace is shared across sessions and CODEX_HOMEs for this
    // account. Never unlink a live lock: a replacement could be locked too.
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(directory.join(name))
        .map_err(|error| format!("cannot open Python test resource lock: {error}"))?;
    check_deadline()?;
    let locked = if shared { file.try_lock_shared() } else { file.try_lock() };
    match locked {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "Python test resource busy: {resource}. This validation did not run. Resume the existing operation or wait for its owner to finish.",
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(format!(
            "cannot lock Python test resource: {error}; this validation did not run",
        )),
    }
}

// Only qualify direct invocations with no cache-affecting CLI or environment
// inputs. In particular flags with operands are opaque to this owner: pytest
// uses positionals to search for config and determine rootdir.
fn default_pytest_invocation(argv: &[String], env: &HashMap<String, String>) -> bool {
    let Some((launcher, args)) = argv.split_first() else { return false; };
    let launcher = launcher.rsplit(['/', '\\']).next().unwrap_or(launcher).to_ascii_lowercase();
    let launcher = launcher.strip_suffix(".exe").unwrap_or(&launcher);
    let options = if launcher == "pytest" {
        args
    } else if launcher == "py" || launcher == "python" || launcher == "python3" {
        let Some((module, options)) = codex_shell_command::validation::python_module(args) else {
            return false;
        };
        if module != "pytest" {
            return false;
        }
        options
    } else {
        return false;
    };
    options.iter().all(|arg| matches!(arg.as_str(), "-q" | "-qq" | "-v" | "-vv" | "-x" | "-s"))
        && !env.iter().any(|(key, value)| !value.is_empty()
            && key.to_ascii_uppercase().starts_with("PYTEST_"))
}

// Resolve the default cache for a proved, option-only launch. Skip no format
// that could be recognized by pytest: a config we cannot prove harmless
// falls back to the broad lock, never to an unrelated cwd cache.
fn default_pytest_cache(
    cwd: &Path,
    check_deadline: &impl Fn() -> Result<(), String>,
) -> Result<Option<PathBuf>, String> {
    let mut root = cwd;
    'ancestors: for ancestor in cwd.ancestors() {
        for name in ["pytest.toml", ".pytest.toml", "pytest.ini", ".pytest.ini", "pyproject.toml", "tox.ini", "setup.cfg"] {
            check_deadline()?;
            let path = ancestor.join(name);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(None),
            };
            if name != "pytest.ini" || !metadata.is_file() || metadata.len() > 64 * 1024 {
                return Ok(None);
            }
            const MAX_CONFIG_BYTES: u64 = 64 * 1024;
            check_deadline()?;
            let Ok(file) = File::open(&path) else {
                return Ok(None);
            };
            check_deadline()?;
            let mut config = String::new();
            if file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut config).is_err()
                || config.len() as u64 > MAX_CONFIG_BYTES
            {
                return Ok(None);
            }
            // pytest.ini is considered even when empty. Treat any spelling
            // of options that can select a different cache as unqualified.
            let config = config.to_ascii_lowercase();
            if config.contains("addopts") || config.contains("cache_dir") {
                return Ok(None);
            }
            root = ancestor;
            break 'ancestors;
        }
    }
    check_deadline()?;
    let cache = root.join(".pytest_cache");
    match dunce::canonicalize(&cache) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A dangling alias does not identify the default cache object.
            check_deadline()?;
            match std::fs::symlink_metadata(&cache) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(cache)),
                _ => Ok(None),
            }
        }
        Err(_) => Ok(None),
    }
}

#[cfg(unix)]
fn native_path_key(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    hex::encode(Sha256::digest(path.as_os_str().as_bytes()))
}

#[cfg(windows)]
fn native_path_key(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    let mut hash = Sha256::new();
    // Retain case-insensitive coordination without conflating different
    // unpaired UTF-16 code units with the display replacement character.
    for decoded in char::decode_utf16(path.as_os_str().encode_wide()) {
        match decoded {
            Ok(ch) => {
                for lower in ch.to_lowercase() {
                    for unit in lower.encode_utf16(&mut [0; 2]) {
                        hash.update(unit.to_le_bytes());
                    }
                }
            }
            Err(unpaired) => hash.update(unpaired.unpaired_surrogate().to_le_bytes()),
        }
    }
    hex::encode(hash.finalize())
}

#[cfg(unix)]
fn coordination_directory(
    check_deadline: &impl Fn() -> Result<(), String>,
) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::MetadataExt;

    // SAFETY: geteuid takes no arguments and only reads the effective uid.
    let uid = unsafe { libc::geteuid() };
    let directory = Path::new("/tmp").join(format!("{LOCK_NAMESPACE}-{uid}"));
    check_deadline()?;
    match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(coordination_error(error)),
    }
    check_deadline()?;
    let metadata = std::fs::symlink_metadata(&directory).map_err(coordination_error)?;
    if !metadata.is_dir() || metadata.uid() != uid || (metadata.mode() & 0o077) != 0 {
        return Err(coordination_error(
            "Python test lock directory is not private to the effective user",
        ));
    }
    Ok(directory)
}

#[cfg(windows)]
fn coordination_directory(
    check_deadline: &impl Fn() -> Result<(), String>,
) -> Result<PathBuf, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData;
    use windows_sys::Win32::UI::Shell::KF_FLAG_DEFAULT;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;

    check_deadline()?;
    let mut wide: *mut u16 = std::ptr::null_mut();
    // SAFETY: The Known Folder API writes an allocated, NUL-terminated path
    // into `wide` (for the current user with a null token). Free it below.
    let result = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_DEFAULT as u32,
            std::ptr::null_mut(),
            &mut wide,
        )
    };
    let profile = if result >= 0 && !wide.is_null() {
        // SAFETY: A successful call guarantees a valid NUL-terminated string.
        let os_string = unsafe {
            let mut len = 0;
            while *wide.add(len) != 0 {
                len += 1;
            }
            OsString::from_wide(std::slice::from_raw_parts(wide, len))
        };
        Ok(PathBuf::from(os_string))
    } else {
        Err(coordination_error(format!(
            "LocalAppData Known Folder lookup failed (HRESULT {result:#010x})"
        )))
    };
    // SAFETY: SHGetKnownFolderPath allocates via the COM task allocator;
    // CoTaskMemFree also accepts NULL (including on failure).
    unsafe { CoTaskMemFree(wide.cast()) };
    let directory = profile?.join("OpenAI").join("Codex").join(LOCK_NAMESPACE);
    check_deadline()?;
    std::fs::create_dir_all(&directory).map_err(coordination_error)?;
    Ok(directory)
}

fn coordination_error(error: impl std::fmt::Display) -> String {
    format!("cannot prepare Python test resource lock: {error}; this validation did not run")
}

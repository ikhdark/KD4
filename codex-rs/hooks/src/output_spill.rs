use std::fs;
use std::fs::Metadata;
use std::fs::TryLockError;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use codex_protocol::ThreadId;
use codex_protocol::items::HookPromptFragment;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_output_truncation::approx_token_count;
use tokio::sync::Mutex;
use tracing::warn;
use uuid::Uuid;

const HOOK_OUTPUTS_DIR: &str = ".codex-hook-outputs";
const HOOK_OUTPUT_TOKEN_LIMIT: usize = 2_500;
const OMITTED_HOOK_INSTRUCTIONS: &str = "Hook instructions omitted in full because they exceed the inline budget; no partial instructions were admitted. Recover the full source before acting on it.";
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);
static LAST_PRUNE: LazyLock<Arc<Mutex<Option<Instant>>>> = LazyLock::new(Arc::default);

#[derive(Clone, Copy)]
struct SpillRetentionPolicy {
    max_age: Duration,
    active_grace: Duration,
    max_files: usize,
    max_bytes: u64,
}

// These are opportunistic cleanup targets, not admission limits. Quota
// cleanup leaves recent payloads alone, so bursts can exceed either target.
const SPILL_RETENTION_POLICY: SpillRetentionPolicy = SpillRetentionPolicy {
    max_age: Duration::from_secs(7 * 24 * 60 * 60),
    active_grace: Duration::from_secs(60 * 60),
    max_files: 512,
    max_bytes: 64 * 1024 * 1024,
};

/// Check a whole hook fragment before any host-specific framing or turn budget.
pub fn hook_output_fits_inline(text: &str) -> bool {
    approx_token_count(text) <= HOOK_OUTPUT_TOKEN_LIMIT
}

struct SpillFile {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

/// Retain the original serialized hook completion in the same per-user,
/// thread-scoped spool as omitted standalone hook instructions.
pub async fn retain_hook_completion_output(
    thread_id: ThreadId,
    output: &[u8],
) -> io::Result<AbsolutePathBuf> {
    let (root, thread_dir) = prepare_spool(thread_id).await?;
    let output = output.to_vec();
    let path = write_output(thread_id, &thread_dir, move |dir| write_spill(dir, &output)).await;
    schedule_prune(root);
    AbsolutePathBuf::from_absolute_path_checked(path?)
}

#[derive(Clone)]
pub(crate) struct HookOutputSpiller;

impl HookOutputSpiller {
    pub(crate) fn new() -> Self {
        Self
    }

    /// Replaces oversized text only after storing the entire fragment under
    /// the user's home/profile directory. The original is returned verbatim
    /// if storage fails: completeness wins over the standalone inline budget.
    pub(crate) async fn maybe_spill_text(&self, thread_id: ThreadId, mut text: String) -> String {
        self.spill_oversized(thread_id, std::slice::from_mut(&mut text), |text| text)
            .await;
        text
    }

    pub(crate) async fn maybe_spill_texts(
        &self,
        thread_id: ThreadId,
        mut texts: Vec<String>,
    ) -> Vec<String> {
        self.spill_oversized(thread_id, &mut texts, |text| text)
            .await;
        texts
    }

    pub(crate) async fn maybe_spill_prompt_fragments(
        &self,
        thread_id: ThreadId,
        mut fragments: Vec<HookPromptFragment>,
    ) -> Vec<HookPromptFragment> {
        self.spill_oversized(thread_id, &mut fragments, |fragment| &mut fragment.text)
            .await;
        fragments
    }

    async fn spill_oversized<T: Send>(
        &self,
        thread_id: ThreadId,
        items: &mut [T],
        text_of: fn(&mut T) -> &mut String,
    ) {
        let mut spool = None;
        // Avoid carrying closure-backed iterator adapters across awaits.
        for item in items {
            let text = text_of(item);
            if hook_output_fits_inline(text) {
                continue;
            }
            let (_, thread_dir) = match spool {
                Some(ref paths) => paths,
                None => {
                    let Ok(paths) = prepare_spool(thread_id).await else {
                        return;
                    };
                    spool.insert(paths)
                }
            };
            // Retain ownership of the original even if the blocking task fails.
            let original = Arc::new(std::mem::take(text));
            let payload = Arc::clone(&original);
            let path = write_output(thread_id, thread_dir, move |dir| {
                write_spill(dir, payload.as_bytes())
            })
            .await;
            *text = match path {
                Ok(path) => format!(
                    "{OMITTED_HOOK_INSTRUCTIONS}\n\nFull hook output saved to: {}\n                     Temporary recovery: quota cleanup may remove this file after one hour, and                      age cleanup may remove it after seven days. If it is gone, ask the hook                      owner for the full instructions instead of acting on the omission.",
                    path.display()
                ),
                Err(_) => Arc::unwrap_or_clone(original),
            };
        }

        if let Some((root, _)) = spool {
            // Queue best-effort maintenance only after delivery has finished its
            // filesystem work. Neither the pass nor its cross-process lock is
            // awaited by a writer.
            schedule_prune(root);
        }
    }
}

async fn prepare_spool(thread_id: ThreadId) -> io::Result<(PathBuf, PathBuf)> {
    tokio::task::spawn_blocking(move || prepare_spool_directories(thread_id))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .inspect_err(|error| {
            warn!(operation = "prepare", %thread_id, %error, "hook spill failed");
        })
}

fn prepare_spool_directories(thread_id: ThreadId) -> io::Result<(PathBuf, PathBuf)> {
    // Do not use a shared temp directory or sweep the historical spool. Its
    // already-issued paths remain at their original locations.
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no absolute hook spool home"))?;
    let root = home.join(HOOK_OUTPUTS_DIR);

    #[cfg(unix)]
    let home_owner = {
        use std::os::unix::fs::MetadataExt;

        let home_metadata = fs::metadata(&home)?;
        if !home_metadata.is_dir() || home_metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "hook spool home is not a directory protected from other users' writes",
            ));
        }
        home_metadata.uid()
    };

    ensure_spool_directory(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if fs::symlink_metadata(&root)?.uid() != home_owner {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "hook spool and home have different owners",
            ));
        }
    }
    let thread_dir = root.join(thread_id.to_string());
    // An old empty directory may disappear between mkdir and validation.
    retry_if_missing(|| ensure_spool_directory(&thread_dir))?;
    Ok((root, thread_dir))
}

fn ensure_spool_directory(path: &Path) -> io::Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => validate_spool_directory(path),
        Err(error) => Err(error),
    }
}

fn validate_spool_directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !is_direct(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hook spool directory is not a direct directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "hook spool directory is not private",
            ));
        }
    }
    Ok(())
}

fn is_direct(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        // The profile supplies the inherited ACL. Do not traverse junctions
        // or other reparse points inside it as spool entries.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    }
    #[cfg(not(windows))]
    {
        !metadata.file_type().is_symlink()
    }
}

fn retry_if_missing<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match operation() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => operation(),
        result => result,
    }
}

async fn write_output(
    thread_id: ThreadId,
    thread_dir: &Path,
    write: impl FnOnce(&Path) -> io::Result<PathBuf> + Send + 'static,
) -> io::Result<PathBuf> {
    let directory = thread_dir.to_path_buf();
    tokio::task::spawn_blocking(move || write(&directory))
        .await
        .map_err(io::Error::other)
        .and_then(|result| result)
        .inspect_err(|error| {
            warn!(operation = "write", path = %thread_dir.display(), %thread_id, %error, "hook spill failed");
        })
}

fn write_spill(thread_dir: &Path, output: &[u8]) -> io::Result<PathBuf> {
    let path = thread_dir.join(format!("{}.txt", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }
    let mut file = match options.open(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Cross-process pruning can atomically remove only an empty
            // directory. Recreate it if that raced with opening the first file.
            retry_if_missing(|| ensure_spool_directory(thread_dir))?;
            options.open(&path)?
        }
        result => result?,
    };
    if let Err(error) = file.write_all(output) {
        drop(file);
        remove_spill_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn schedule_prune(root: PathBuf) {
    let Ok(mut last_prune) = Arc::clone(&LAST_PRUNE).try_lock_owned() else {
        return;
    };
    if last_prune.is_some_and(|last| last.elapsed() < PRUNE_INTERVAL) {
        return;
    }
    // Detach from the delivery runtime: shutdown of a one-shot hook caller
    // need not wait for a filesystem sweep.
    if let Err(error) = std::thread::Builder::new()
        .name("hook-spool-prune".into())
        .spawn(move || {
            // Keep the in-process guard for the full pass even if it takes
            // longer than the scheduling interval.
            *last_prune = Some(Instant::now());
            if let Err(error) = prune_crash_leftovers(&root) {
                warn!(operation = "prune", path = %root.display(), %error, "hook spool maintenance failed");
            }
        })
    {
        warn!(operation = "start prune", %error, "hook spool maintenance failed");
    }
}

fn prune_crash_leftovers(root: &Path) -> io::Result<()> {
    validate_spool_directory(root)?;
    let lock_path = root.join(".prune.lock");
    match fs::symlink_metadata(&lock_path) {
        Ok(metadata) if metadata.is_file() && is_direct(&metadata) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hook spool maintenance lock is not a direct file",
            ));
        }
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    match lock.try_lock() {
        Ok(()) => prune_crash_leftovers_at(root, SPILL_RETENTION_POLICY, SystemTime::now()),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn prune_crash_leftovers_at(
    root: &Path,
    policy: SpillRetentionPolicy,
    now: SystemTime,
) -> io::Result<()> {
    let mut eligible = Vec::new();
    let mut retained_count = 0;
    let mut retained_bytes = 0_u128;

    for entry in fs::read_dir(root)? {
        let Some(entry) = spool_entry("read spool entry", root, entry) else {
            continue;
        };
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| ThreadId::from_string(name).is_ok())
        {
            continue;
        }
        let thread_dir = entry.path();
        let Some(metadata) =
            spool_entry("read thread directory metadata", &thread_dir, entry.metadata())
        else {
            continue;
        };
        if !metadata.is_dir() || !is_direct(&metadata) {
            continue;
        }
        let Some(entries) =
            spool_entry("open thread directory", &thread_dir, fs::read_dir(&thread_dir))
        else {
            continue;
        };
        let mut entries = entries.peekable();
        if entries.peek().is_none() {
            drop(entries);
            if spool_entry("read directory mtime", &thread_dir, metadata.modified())
                .is_some_and(|modified| age_at(now, modified) >= policy.active_grace)
            {
                reclaim_empty_directory(&thread_dir);
            }
            continue;
        }

        for entry in entries {
            let Some(entry) = spool_entry("read thread entry", &thread_dir, entry) else {
                continue;
            };
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("txt")
                || !path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .is_some_and(|name| Uuid::parse_str(name).is_ok())
            {
                continue;
            }
            let Some(metadata) = spool_entry("read payload metadata", &path, entry.metadata()) else {
                continue;
            };
            if !metadata.is_file() || !is_direct(&metadata) {
                continue;
            }
            let Some(modified) = spool_entry("read payload mtime", &path, metadata.modified())
            else {
                continue;
            };
            let age = age_at(now, modified);
            if age <= policy.max_age || !remove_spill_file(&path) {
                let len = metadata.len();
                retained_count += 1;
                retained_bytes += u128::from(len);
                if age >= policy.active_grace {
                    eligible.push(SpillFile { path, modified, len });
                }
            }
        }
    }

    if retained_count <= policy.max_files && retained_bytes <= u128::from(policy.max_bytes) {
        return Ok(());
    }
    eligible.sort_unstable_by_key(|file| file.modified);
    for file in &eligible {
        if retained_count <= policy.max_files && retained_bytes <= u128::from(policy.max_bytes) {
            break;
        }
        if remove_spill_file(&file.path) {
            retained_count -= 1;
            retained_bytes -= u128::from(file.len);
        }
    }

    Ok(())
}

fn reclaim_empty_directory(directory: &Path) {
    // Atomic rmdir either wins before a writer opens its file (the writer
    // retries) or leaves the directory alone. Never recursively delete here.
    match fs::remove_dir(directory) {
        Ok(()) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(error) => {
            warn!(operation = "remove directory", path = %directory.display(), %error, "hook spool maintenance entry failed");
        }
    }
}

fn spool_entry<T>(operation: &'static str, path: &Path, result: io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            warn!(operation = operation, path = %path.display(), %error, "hook spool maintenance entry failed");
            None
        }
    }
}

fn age_at(now: SystemTime, modified: SystemTime) -> Duration {
    now.duration_since(modified).unwrap_or_default()
}

fn remove_spill_file(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            warn!(operation = "remove file", path = %path.display(), %error, "hook spool file removal failed");
            false
        }
    }
}

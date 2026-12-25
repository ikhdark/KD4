use std::fs;
use std::fs::File;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;
use std::sync::TryLockError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

mod embedded_policy;

const MAX_BYTES: u64 = 1024 * 1024;

enum Source {
    Embedded(Arc<str>),
    Override(OverrideSource),
}

enum RefreshMode {
    Wait,
    UsePublishedIfBusy,
}

struct OverrideSource {
    path: PathBuf,
    initialized: OnceLock<()>,
    published: RwLock<Arc<str>>,
    reader: Mutex<OverrideReader>,
    refresh_started: AtomicU64,
}

#[derive(Default)]
struct OverrideReader {
    read_buffer: String,
    normalized_buffer: String,
    last_error: Option<String>,
    refresh_completed: u64,
}

impl OverrideSource {
    fn acquire(&self, mode: RefreshMode) -> Arc<str> {
        let observed = self.refresh_started.load(Ordering::SeqCst);
        if self.initialized.get().is_none() {
            // Never return the embedded fallback merely because the first
            // observation of a configured override is still in progress.
            self.initialized.get_or_init(|| {
                let mut reader = self
                    .reader
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.refresh(&mut reader);
            });
        } else {
            let reader = match mode {
                RefreshMode::Wait => Some(
                    self.reader
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                ),
                RefreshMode::UsePublishedIfBusy => match self.reader.try_lock() {
                    Ok(reader) => Some(reader),
                    Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
                    Err(TryLockError::WouldBlock) => None,
                },
            };
            if let Some(mut reader) = reader
                && reader.refresh_completed <= observed
            {
                self.refresh(&mut reader);
            }
        }
        self.published()
    }

    fn published(&self) -> Arc<str> {
        Arc::clone(
            &self
                .published
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn refresh(&self, reader: &mut OverrideReader) {
        // A waiting request may reuse this attempt only if its boundary
        // preceded the start of the filesystem observation. Do not cache by
        // timestamp: a replacement may have identical filesystem metadata.
        let generation = self.refresh_started.load(Ordering::Relaxed).saturating_add(1);
        self.refresh_started.store(generation, Ordering::SeqCst);
        match read_override(
            &self.path,
            &mut reader.read_buffer,
            &mut reader.normalized_buffer,
        ) {
            Ok(text) => {
                let published = self.published();
                if Arc::ptr_eq(&published, embedded_prompt()) || published.as_ref() != text {
                    let text = Arc::from(text);
                    *self
                        .published
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = text;
                }
                reader.last_error = None;
            }
            Err(error) => {
                let message = error.to_string();
                if reader.last_error.as_ref() != Some(&message) {
                    tracing::debug!(path = %self.path.display(), %error, "retaining last valid default instructions");
                    reader.last_error = Some(message);
                }
            }
        }
        reader.refresh_completed = generation;
    }
}

fn read_override<'a>(
    path: &Path,
    read_buffer: &'a mut String,
    normalized_buffer: &'a mut String,
) -> io::Result<&'a str> {
    let require_file = |metadata: &fs::Metadata| {
        if metadata.is_file() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "default instructions must be a regular file",
            ))
        }
    };
    // Check before opening as well, since opening a FIFO can block.
    require_file(&fs::metadata(path)?)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_DELETE: u32 = 0x4;
        // Refuse an active in-place writer, but allow a completed replacement
        // to be renamed over this path while the old handle is still readable.
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let file = options.open(path)?;
    let before = file.metadata()?;
    require_file(&before)?;

    read_buffer.clear();
    if before.len() <= MAX_BYTES {
        (&file).take(MAX_BYTES + 1).read_to_string(read_buffer)?;
    }
    let text = read_buffer.trim();
    if read_buffer.len() as u64 > MAX_BYTES || text.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "default instructions must be nonempty UTF-8, at most 1 MiB",
        ));
    }
    let after = file.metadata()?;
    if read_buffer.len() as u64 != before.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "default instructions changed while being read",
        ));
    }

    // Transport the same Markdown policy on CRLF and LF checkouts. Keep
    // interior whitespace, including lone CR bytes, unchanged.
    if text.contains("\r\n") {
        normalized_buffer.clear();
        for (index, part) in text.split("\r\n").enumerate() {
            if index > 0 {
                normalized_buffer.push('\n');
            }
            normalized_buffer.push_str(part);
        }
        Ok(normalized_buffer.as_str())
    } else {
        Ok(text)
    }
}

/// Get instructions for setup. While a refresh is already reading an override,
/// setup can reuse the last published snapshot instead of queuing another read.
pub fn default_base_instructions() -> String {
    default_instructions(RefreshMode::UsePublishedIfBusy).to_string()
}

/// Refresh at a deliberate request boundary. Return the compiled default
/// unless an absolute policy override was configured before startup, and keep
/// the last valid text on read failure. Never consult the task's cwd.
///
/// Publishers must write a separate, complete regular file and atomically
/// rename it over the configured path. Plain UTF-8 has no end-of-version
/// marker, so a reader cannot reliably distinguish a paused in-place writer's
/// nonempty prefix from a complete version.
pub fn default_base_instructions_shared() -> Arc<str> {
    default_instructions(RefreshMode::Wait)
}

/// Refresh once and retain the checkpoint source only for the compiled policy
/// snapshot. An authored replacement keeps its own annotations, if any.
pub fn default_base_policy_shared() -> (Arc<str>, Option<&'static str>) {
    let text = default_base_instructions_shared();
    let references = Arc::ptr_eq(&text, embedded_prompt()).then_some(EMBEDDED_CHECKPOINT_POLICY);
    (text, references)
}

/// The compiled default needs no filesystem refresh or blocking-pool dispatch.
/// Even a missing or invalid configured override must take the refresh path.
pub fn embedded_base_policy_if_not_overridden() -> Option<(Arc<str>, Option<&'static str>)> {
    match default_source() {
        Source::Embedded(text) => Some((Arc::clone(text), Some(EMBEDDED_CHECKPOINT_POLICY))),
        Source::Override(_) => None,
    }
}

fn embedded_prompt() -> &'static Arc<str> {
    static EMBEDDED: OnceLock<Arc<str>> = OnceLock::new();
    EMBEDDED.get_or_init(|| Arc::from(BASE_INSTRUCTIONS_DEFAULT.trim()))
}

pub const BASE_INSTRUCTIONS_DEFAULT: &str = crate::compiled_base_policy!();
const EMBEDDED_CHECKPOINT_POLICY: &str = crate::compiled_base_policy!(@render references);

fn default_source() -> &'static Source {
    static SOURCE: OnceLock<Source> = OnceLock::new();
    SOURCE.get_or_init(|| {
        let embedded = Arc::clone(embedded_prompt());
        let override_path = std::env::var_os("CODEX_DEFAULT_INSTRUCTIONS_FILE")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        match override_path {
            Some(path) => Source::Override(OverrideSource {
                path,
                initialized: OnceLock::new(),
                published: RwLock::new(embedded),
                reader: Mutex::new(OverrideReader::default()),
                refresh_started: AtomicU64::new(0),
            }),
            None => Source::Embedded(embedded),
        }
    })
}

fn default_instructions(mode: RefreshMode) -> Arc<str> {
    match default_source() {
        Source::Embedded(text) => Arc::clone(text),
        Source::Override(source) => source.acquire(mode),
    }
}

/// Base instructions for the model in a thread. Corresponds to the `instructions` field in the ResponsesAPI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema, TS)]
#[serde(rename = "base_instructions", rename_all = "snake_case")]
pub struct BaseInstructions {
    pub text: String,
}

impl Default for BaseInstructions {
    fn default() -> Self {
        Self {
            text: default_base_instructions(),
        }
    }
}

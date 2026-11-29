use std::fs::File;
use std::io;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use crate::models::BASE_INSTRUCTIONS_DEFAULT;

const DEFAULT_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/prompts/base_instructions/default.md"
);
const MAX_BYTES: u64 = 1024 * 1024;

struct Snapshot {
    path: PathBuf,
    text: Arc<str>,
    read_buffer: String,
    last_error: Option<String>,
}

impl Snapshot {
    fn refresh(&mut self) -> Arc<str> {
        self.read_buffer.clear();
        let result = (|| {
            File::open(&self.path)?
                .take(MAX_BYTES + 1)
                .read_to_string(&mut self.read_buffer)?;
            let text = self.read_buffer.trim();
            if self.read_buffer.len() as u64 > MAX_BYTES || text.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "default instructions must be nonempty UTF-8, at most 1 MiB",
                ));
            }
            if self.text.as_ref() != text {
                self.text = Arc::from(text);
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.last_error = None,
            Err(error) => {
                let message = error.to_string();
                if self.last_error.as_ref() != Some(&message) {
                    tracing::debug!(path = %self.path.display(), %error, "retaining last valid default instructions");
                    self.last_error = Some(message);
                }
            }
        }
        Arc::clone(&self.text)
    }
}

pub fn default_base_instructions() -> String {
    default_base_instructions_shared().to_string()
}

/// Read the trusted default policy afresh, retaining the last valid text on failure.
/// Reuse the shared text only when the observed trimmed bytes match. Never discover
/// policy relative to a task's cwd. Packaged binaries without the build checkout
/// retain the embedded fallback; relocated builds may select an absolute source
/// with CODEX_DEFAULT_INSTRUCTIONS_FILE before process startup.
pub fn default_base_instructions_shared() -> Arc<str> {
    static SNAPSHOT: OnceLock<Mutex<Snapshot>> = OnceLock::new();
    let snapshot = SNAPSHOT.get_or_init(|| {
        let path = std::env::var_os("CODEX_DEFAULT_INSTRUCTIONS_FILE")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PATH));
        Mutex::new(Snapshot {
            path,
            text: Arc::from(BASE_INSTRUCTIONS_DEFAULT.trim()),
            read_buffer: String::new(),
            last_error: None,
        })
    });
    // Serialize bounded reads so an older concurrent acquisition cannot replace
    // a newer snapshot. This lock never spans an await or calls another owner.
    snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .refresh()
}

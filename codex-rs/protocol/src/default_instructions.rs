use std::fs::File;
use std::io;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use crate::models::BASE_INSTRUCTIONS_DEFAULT;

const MAX_BYTES: u64 = 1024 * 1024;

enum Source {
    Embedded(Arc<str>),
    Override(Mutex<Snapshot>),
}

struct Snapshot {
    path: PathBuf,
    text: Arc<str>,
    read_buffer: String,
    normalized_buffer: String,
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
            // Transport the same Markdown policy on CRLF and LF checkouts.
            // Keep interior whitespace, including lone CR bytes, unchanged.
            let text = if text.contains("\r\n") {
                self.normalized_buffer.clear();
                for (index, part) in text.split("\r\n").enumerate() {
                    if index > 0 {
                        self.normalized_buffer.push('\n');
                    }
                    self.normalized_buffer.push_str(part);
                }
                self.normalized_buffer.as_str()
            } else {
                text
            };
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

/// Return the compiled default unless an absolute policy override was explicitly
/// configured before startup. The override retains its last valid text on read
/// failure; the default never consults the checkout or the task's cwd.
pub fn default_base_instructions_shared() -> Arc<str> {
    static SOURCE: OnceLock<Source> = OnceLock::new();
    let source = SOURCE.get_or_init(|| {
        let embedded = Arc::from(BASE_INSTRUCTIONS_DEFAULT.trim().replace("\r\n", "\n"));
        let override_path = std::env::var_os("CODEX_DEFAULT_INSTRUCTIONS_FILE")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        match override_path {
            Some(path) => Source::Override(Mutex::new(Snapshot {
                path,
                text: embedded,
                read_buffer: String::new(),
                normalized_buffer: String::new(),
                last_error: None,
            })),
            None => Source::Embedded(embedded),
        }
    });
    match source {
        Source::Embedded(text) => Arc::clone(text),
        // Serialize override reads so an older concurrent acquisition cannot
        // replace a newer snapshot. The lock never spans an await.
        Source::Override(snapshot) => snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refresh(),
    }
}

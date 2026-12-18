use std::io::Result as IoResult;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::Registry;

const LOG_FORMAT_ENV_VAR: &str = "LOG_FORMAT";
const DEFAULT_STDERR_LOG_FILTER: &str = "warn";

fn default_stderr_log_filter() -> EnvFilter {
    EnvFilter::new(DEFAULT_STDERR_LOG_FILTER)
}

fn stderr_log_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| default_stderr_log_filter())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogFormat {
    Default,
    Json,
}

pub(super) type StderrLogLayer = Box<dyn Layer<Registry> + Send + Sync + 'static>;

const STDERR_LOG_QUEUE_EVENTS: usize = 1024;
const STDERR_LOG_QUEUE_BYTES: usize = 1024 * 1024;
const STDERR_LOG_SHUTDOWN_FLUSH: Duration = Duration::from_secs(1);

struct StderrLogQueue {
    events: std::collections::VecDeque<Vec<u8>>,
    bytes: usize,
    dropped: u64,
    writing: bool,
}

/// Bounded, best-effort delivery for diagnostic stderr tracing only. Protocol
/// messages, answer output and audit receipts never travel through this queue,
/// so a full queue can only lose diagnostics, and it counts every one it loses.
struct StderrLog {
    queue: std::sync::Mutex<StderrLogQueue>,
    pending: std::sync::Condvar,
    idle: std::sync::Condvar,
    json: AtomicBool,
    drain_started: std::sync::OnceLock<bool>,
}

static STDERR_LOG: StderrLog = StderrLog {
    queue: std::sync::Mutex::new(StderrLogQueue {
        events: std::collections::VecDeque::new(),
        bytes: 0,
        dropped: 0,
        writing: false,
    }),
    pending: std::sync::Condvar::new(),
    idle: std::sync::Condvar::new(),
    json: AtomicBool::new(false),
    drain_started: std::sync::OnceLock::new(),
};

impl StderrLog {
    fn lock_queue(&self) -> std::sync::MutexGuard<'_, StderrLogQueue> {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn enqueue(&'static self, event: &[u8]) {
        let drain_started = *self.drain_started.get_or_init(|| {
            std::thread::Builder::new()
                .name("app-server-stderr-log".to_string())
                .spawn(move || self.drain())
                .is_ok()
        });
        if !drain_started {
            // Without a drain thread nothing would ever be delivered.
            let _ = std::io::Write::write_all(&mut std::io::stderr(), event);
            return;
        }
        let mut queue = self.lock_queue();
        if queue.events.len() >= STDERR_LOG_QUEUE_EVENTS
            || queue.bytes.saturating_add(event.len()) > STDERR_LOG_QUEUE_BYTES
        {
            // Counted under the queue lock so the drain reports it with the
            // batch that was pending when the event was refused.
            queue.dropped = queue.dropped.saturating_add(1);
            drop(queue);
            self.pending.notify_one();
            return;
        }
        queue.bytes += event.len();
        queue.events.push_back(event.to_vec());
        drop(queue);
        self.pending.notify_one();
    }

    fn drain(&self) {
        let mut batch = std::collections::VecDeque::new();
        loop {
            let dropped = {
                let mut queue = self.lock_queue();
                queue.writing = false;
                if queue.events.is_empty() && queue.dropped == 0 {
                    self.idle.notify_all();
                }
                while queue.events.is_empty() && queue.dropped == 0 {
                    queue = self
                        .pending
                        .wait(queue)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                std::mem::swap(&mut queue.events, &mut batch);
                queue.bytes = 0;
                queue.writing = true;
                std::mem::take(&mut queue.dropped)
            };
            let mut stderr = std::io::stderr().lock();
            for event in batch.drain(..) {
                let _ = std::io::Write::write_all(&mut stderr, &event);
            }
            if dropped > 0 {
                let notice = if self.json.load(std::sync::atomic::Ordering::Relaxed) {
                    format!(
                        "{{\"level\":\"WARN\",\"fields\":{{\"message\":\"stderr log queue was full; diagnostic events were dropped\",\"dropped\":{dropped}}},\"target\":\"codex_app_server::stderr_log\"}}\n"
                    )
                } else {
                    format!(
                        " WARN codex_app_server::stderr_log: stderr log queue was full; dropped {dropped} diagnostic events\n"
                    )
                };
                let _ = std::io::Write::write_all(&mut stderr, notice.as_bytes());
            }
            let _ = std::io::Write::flush(&mut stderr);
        }
    }

    /// Waits, up to `timeout`, for queued diagnostics to reach stderr.
    fn flush(&self, timeout: Duration) {
        if self.drain_started.get() != Some(&true) {
            return;
        }
        let queue = self.lock_queue();
        let _ = self
            .idle
            .wait_timeout_while(queue, timeout, |queue| {
                !queue.events.is_empty() || queue.writing || queue.dropped > 0
            });
    }
}

#[derive(Clone, Copy)]
struct StderrLogWriter;

impl StderrLogWriter {
    fn new(format: LogFormat) -> Self {
        STDERR_LOG.json.store(
            matches!(format, LogFormat::Json),
            std::sync::atomic::Ordering::Relaxed,
        );
        Self
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for StderrLogWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        *self
    }
}

impl std::io::Write for StderrLogWriter {
    // The fmt layer hands over one whole formatted event per call.
    fn write(&mut self, event: &[u8]) -> IoResult<usize> {
        STDERR_LOG.enqueue(event);
        Ok(event.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl LogFormat {
    fn from_env_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase) {
            Some(value) if value == "json" => Self::Json,
            _ => Self::Default,
        }
    }
}

fn log_format_from_env() -> LogFormat {
    let value = std::env::var(LOG_FORMAT_ENV_VAR).ok();
    LogFormat::from_env_value(value.as_deref())
}

pub(super) fn layer() -> StderrLogLayer {
    // Install a simple subscriber so `tracing` output is visible. Users can
    // control the log level with `RUST_LOG` and switch to JSON logs with
    // `LOG_FORMAT=json`.
    // SQLx enters the caller's span for every worker command. Avoid synchronous
    // stderr writes on entry/exit while that worker may hold a write transaction.
    // Keep span boundaries, busy/idle timings, and explicit events.
    match log_format_from_env() {
        LogFormat::Json => tracing_subscriber::fmt::layer()
            .json()
            .with_writer(StderrLogWriter::new(LogFormat::Json))
            .with_span_events(
                tracing_subscriber::fmt::format::FmtSpan::NEW
                    | tracing_subscriber::fmt::format::FmtSpan::CLOSE,
            )
            .with_filter(stderr_log_filter())
            .boxed(),
        LogFormat::Default => tracing_subscriber::fmt::layer()
            .with_writer(StderrLogWriter::new(LogFormat::Default))
            .with_span_events(
                tracing_subscriber::fmt::format::FmtSpan::NEW
                    | tracing_subscriber::fmt::format::FmtSpan::CLOSE,
            )
            .with_filter(stderr_log_filter())
            .boxed(),
    }
}

pub(super) fn flush_on_shutdown() {
    STDERR_LOG.flush(STDERR_LOG_SHUTDOWN_FLUSH);
}

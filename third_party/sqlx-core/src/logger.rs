use crate::{connection::LogSettings, sql_str::SqlStr};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

// Yes these look silly. `tracing` doesn't currently support dynamic levels
// https://github.com/tokio-rs/tracing/issues/372
#[doc(hidden)]
#[macro_export]
macro_rules! private_tracing_dynamic_enabled {
    (target: $target:expr, $level:expr) => {{
        use ::tracing::Level;

        match $level {
            Level::ERROR => ::tracing::enabled!(target: $target, Level::ERROR),
            Level::WARN => ::tracing::enabled!(target: $target, Level::WARN),
            Level::INFO => ::tracing::enabled!(target: $target, Level::INFO),
            Level::DEBUG => ::tracing::enabled!(target: $target, Level::DEBUG),
            Level::TRACE => ::tracing::enabled!(target: $target, Level::TRACE),
        }
    }};
    ($level:expr) => {{
        $crate::private_tracing_dynamic_enabled!(target: module_path!(), $level)
    }};
}

#[doc(hidden)]
#[macro_export]
macro_rules! private_tracing_dynamic_event {
    (target: $target:expr, $level:expr, $($args:tt)*) => {{
        use ::tracing::Level;

        match $level {
            Level::ERROR => ::tracing::event!(target: $target, Level::ERROR, $($args)*),
            Level::WARN => ::tracing::event!(target: $target, Level::WARN, $($args)*),
            Level::INFO => ::tracing::event!(target: $target, Level::INFO, $($args)*),
            Level::DEBUG => ::tracing::event!(target: $target, Level::DEBUG, $($args)*),
            Level::TRACE => ::tracing::event!(target: $target, Level::TRACE, $($args)*),
        }
    }};
}

#[doc(hidden)]
pub fn private_level_filter_to_levels(
    filter: log::LevelFilter,
) -> Option<(tracing::Level, log::Level)> {
    let tracing_level = match filter {
        log::LevelFilter::Error => Some(tracing::Level::ERROR),
        log::LevelFilter::Warn => Some(tracing::Level::WARN),
        log::LevelFilter::Info => Some(tracing::Level::INFO),
        log::LevelFilter::Debug => Some(tracing::Level::DEBUG),
        log::LevelFilter::Trace => Some(tracing::Level::TRACE),
        log::LevelFilter::Off => None,
    };

    tracing_level.zip(filter.to_level())
}

pub(crate) fn private_level_filter_to_trace_level(
    filter: log::LevelFilter,
) -> Option<tracing::Level> {
    private_level_filter_to_levels(filter).map(|(level, _)| level)
}

pub struct QueryLogger {
    sql: SqlStr,
    rows_returned: u64,
    rows_affected: u64,
    start: Instant,
    settings: LogSettings,
    finished: AtomicBool,
}

impl QueryLogger {
    pub fn new(sql: SqlStr, settings: LogSettings) -> Self {
        Self {
            sql,
            rows_returned: 0,
            rows_affected: 0,
            start: Instant::now(),
            settings,
            finished: AtomicBool::new(false),
        }
    }

    pub fn increment_rows_returned(&mut self) {
        self.rows_returned += 1;
    }

    pub fn increase_rows_affected(&mut self, n: u64) {
        self.rows_affected += n;
    }

    pub fn sql(&self) -> &SqlStr {
        &self.sql
    }

    /// Emit query completion once. Dropping the logger after this call will not
    /// emit a second record, even if the slow statement threshold has since passed.
    pub fn finish(&self) {
        if self.finished.swap(true, Ordering::Relaxed) {
            return;
        }

        let elapsed = self.start.elapsed();
        let was_slow = elapsed >= self.settings.slow_statements_duration;

        let lvl = if was_slow {
            self.settings.slow_statements_level
        } else {
            self.settings.statements_level
        };

        if let Some(tracing_level) = private_level_filter_to_trace_level(lvl) {
            // Let the actual event and tracing's log bridge check their filters.
            // Construct the strings only if either one evaluates the event fields.
            let text = OnceCell::new();
            let fields = || {
                text.get_or_init(|| QueryText::new(self.sql.as_str()))
                    .fields()
            };

            if was_slow {
                private_tracing_dynamic_event!(
                    target: "sqlx::query",
                    tracing_level,
                    summary = fields().0,
                    db.statement = fields().1,
                    rows_affected = self.rows_affected,
                    rows_returned = self.rows_returned,
                    // Human-friendly - includes units (usually ms). Also kept for backward compatibility
                    ?elapsed,
                    // Search friendly - numeric
                    elapsed_secs = elapsed.as_secs_f64(),
                    // When logging to JSON, one can trigger alerts from the presence of this field.
                    slow_threshold=?self.settings.slow_statements_duration,
                    // Make sure to use "slow" in the message as that's likely
                    // what people will grep for.
                    "slow statement: execution time exceeded alert threshold"
                );
            } else {
                private_tracing_dynamic_event!(
                    target: "sqlx::query",
                    tracing_level,
                    summary = fields().0,
                    db.statement = fields().1,
                    rows_affected = self.rows_affected,
                    rows_returned = self.rows_returned,
                    // Human-friendly - includes units (usually ms). Also kept for backward compatibility
                    ?elapsed,
                    // Search friendly - numeric
                    elapsed_secs = elapsed.as_secs_f64(),
                );
            }
        }
    }
}

impl Drop for QueryLogger {
    fn drop(&mut self) {
        self.finish();
    }
}

fn query_summary_words(sql: &str) -> SmallVec<[&str; 4]> {
    sql.split_whitespace().take(4).collect()
}

pub fn parse_query_summary(sql: &str) -> String {
    query_summary_words(sql).join(" ")
}

struct QueryText<'a> {
    text: Cow<'a, str>,
    summary_len: usize,
}

impl<'a> QueryText<'a> {
    fn new(sql: &'a str) -> Self {
        let words = query_summary_words(sql);
        if sql.is_empty() || sql.split(' ').eq(words.iter().copied()) {
            return Self {
                text: Cow::Borrowed(sql),
                summary_len: sql.len(),
            };
        }

        const ELLIPSIS: &str = " …";
        let summary_len = words.iter().map(|word| word.len()).sum::<usize>()
            + words.len().saturating_sub(1)
            + ELLIPSIS.len();
        // Keep both fields as strings for visitors that use record_str. Use a
        // single buffer, with the complete SQL copied only when it is emitted.
        let mut text = String::with_capacity(summary_len + sql.len() + 3);
        for (i, word) in words.iter().enumerate() {
            if i != 0 {
                text.push(' ');
            }
            text.push_str(word);
        }
        text.push_str(ELLIPSIS);
        text.push_str("\n\n");
        text.push_str(sql);
        text.push('\n');

        Self {
            text: Cow::Owned(text),
            summary_len,
        }
    }

    fn fields(&self) -> (&str, &str) {
        self.text.split_at(self.summary_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Level, Metadata, Subscriber};

    const SQL: &str = " SELECT\t1 FROM widgets WHERE a = 2 ";

    #[derive(Default)]
    struct QueryEvent {
        level: Option<Level>,
        summary: String,
        statement: String,
        rows_returned: u64,
        rows_affected: u64,
        slow: bool,
    }

    impl Visit for QueryEvent {
        fn record_str(&mut self, field: &Field, value: &str) {
            match field.name() {
                "summary" => value.clone_into(&mut self.summary),
                "db.statement" => value.clone_into(&mut self.statement),
                _ => {}
            }
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            match field.name() {
                "rows_returned" => self.rows_returned = value,
                "rows_affected" => self.rows_affected = value,
                _ => {}
            }
        }

        fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    }

    struct Capture {
        filter: fn(&Metadata<'_>) -> bool,
        events: Arc<Mutex<Vec<QueryEvent>>>,
    }

    impl Subscriber for Capture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "sqlx::query" && (self.filter)(metadata)
        }

        fn event(&self, event: &Event<'_>) {
            let mut captured = QueryEvent {
                level: Some(*event.metadata().level()),
                slow: event.metadata().fields().field("slow_threshold").is_some(),
                ..QueryEvent::default()
            };
            event.record(&mut captured);
            self.events.lock().unwrap().push(captured);
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            unreachable!()
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}

        fn record_follows_from(&self, _: &Id, _: &Id) {}

        fn enter(&self, _: &Id) {}

        fn exit(&self, _: &Id) {}
    }

    #[test]
    fn query_events_use_real_metadata_and_finish_once() {
        let filters: [fn(&Metadata<'_>) -> bool; 3] = [
            |metadata| metadata.is_event(),
            |metadata| metadata.fields().field("db.statement").is_some(),
            |metadata| *metadata.level() <= Level::DEBUG,
        ];
        for filter in filters {
            let events = Arc::new(Mutex::new(Vec::new()));
            let capture = Capture {
                filter,
                events: events.clone(),
            };
            tracing::subscriber::with_default(capture, || {
                let mut logger = QueryLogger::new(
                    SqlStr::from_static(SQL),
                    LogSettings {
                        slow_statements_duration: Duration::MAX,
                        ..LogSettings::default()
                    },
                );
                logger.increment_rows_returned();
                logger.finish();
                assert_eq!(events.lock().unwrap().len(), 1);
                logger.finish();
                drop(logger);

                let mut slow = QueryLogger::new(
                    SqlStr::from_static(SQL),
                    LogSettings {
                        slow_statements_duration: Duration::ZERO,
                        ..LogSettings::default()
                    },
                );
                slow.increase_rows_affected(2);
                drop(slow);

                drop(QueryLogger::new(
                    SqlStr::from_static(SQL),
                    LogSettings {
                        statements_level: log::LevelFilter::Off,
                        slow_statements_duration: Duration::MAX,
                        ..LogSettings::default()
                    },
                ));
            });

            let events = events.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].level, Some(Level::DEBUG));
            assert!(!events[0].slow);
            assert_eq!(events[0].rows_returned, 1);
            assert_eq!(events[1].level, Some(Level::WARN));
            assert!(events[1].slow);
            assert_eq!(events[1].rows_affected, 2);
            for event in events.iter() {
                assert_eq!(event.summary, "SELECT 1 FROM widgets …");
                assert_eq!(event.statement, format!("\n\n{SQL}\n"));
            }
        }
    }

    #[test]
    fn query_text_preserves_summary_and_statement_bytes() {
        for sql in ["", "SELECT 1", "SELECT α FROM β", SQL, "   ", "a\u{a0}b  c"] {
            let summary = parse_query_summary(sql);
            let query = QueryText::new(sql);
            if summary == sql {
                assert!(matches!(query.text, Cow::Borrowed(_)));
                assert_eq!(query.fields(), (sql, ""));
            } else {
                assert_eq!(
                    query.fields(),
                    (
                        format!("{summary} …").as_str(),
                        format!("\n\n{sql}\n").as_str(),
                    ),
                );
            }
        }
    }
}

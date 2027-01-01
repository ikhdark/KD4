use super::{Format, FormatEvent, FormatFields, FormatTime, Writer};
use crate::{
    field::{RecordFields, VisitOutput},
    fmt::{
        fmt_layer::{FmtContext, FormattedFields},
        writer::WriteAdaptor,
    },
    registry::{LookupSpan, SpanRef},
};
use alloc::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::{self, Write},
    format,
    string::{String, ToString},
};
use serde::ser::{SerializeMap, Serializer as _};
use serde_json::{Map, Serializer, Value};
use tracing_core::{
    field::{self, Field},
    span::Record,
    Event, Subscriber,
};
use tracing_serde::AsSerde;

#[cfg(feature = "tracing-log")]
use tracing_log::NormalizeEvent;

/// Marker for [`Format`] that indicates that the newline-delimited JSON log
/// format should be used.
///
/// This formatter is intended for production use with systems where structured
/// logs are consumed as JSON by analysis and viewing tools. The JSON output is
/// not optimized for human readability; instead, it should be pretty-printed
/// using external JSON tools such as `jq`, or using a JSON log viewer.
///
/// # Example Output
///
/// <pre><font color="#4E9A06"><b>:;</b></font> <font color="#4E9A06">cargo</font> run --example fmt-json
/// <font color="#4E9A06"><b>    Finished</b></font> dev [unoptimized + debuginfo] target(s) in 0.08s
/// <font color="#4E9A06"><b>     Running</b></font> `target/debug/examples/fmt-json`
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821315Z&quot;,&quot;level&quot;:&quot;INFO&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;preparing to shave yaks&quot;,&quot;number_of_yaks&quot;:3},&quot;target&quot;:&quot;fmt_json&quot;}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821422Z&quot;,&quot;level&quot;:&quot;INFO&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;shaving yaks&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821495Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;hello! I&apos;m gonna shave a yak&quot;,&quot;excitement&quot;:&quot;yay!&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:1,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821546Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;yak shaved successfully&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:1,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821598Z&quot;,&quot;level&quot;:&quot;DEBUG&quot;,&quot;fields&quot;:{&quot;yak&quot;:1,&quot;shaved&quot;:true},&quot;target&quot;:&quot;yak_events&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821637Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;yaks_shaved&quot;:1},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821684Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;hello! I&apos;m gonna shave a yak&quot;,&quot;excitement&quot;:&quot;yay!&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:2,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821727Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;yak shaved successfully&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:2,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821773Z&quot;,&quot;level&quot;:&quot;DEBUG&quot;,&quot;fields&quot;:{&quot;yak&quot;:2,&quot;shaved&quot;:true},&quot;target&quot;:&quot;yak_events&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821806Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;yaks_shaved&quot;:2},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821909Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;hello! I&apos;m gonna shave a yak&quot;,&quot;excitement&quot;:&quot;yay!&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:3,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.821956Z&quot;,&quot;level&quot;:&quot;WARN&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;could not locate yak&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;},{&quot;yak&quot;:3,&quot;name&quot;:&quot;shave&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.822006Z&quot;,&quot;level&quot;:&quot;DEBUG&quot;,&quot;fields&quot;:{&quot;yak&quot;:3,&quot;shaved&quot;:false},&quot;target&quot;:&quot;yak_events&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.822041Z&quot;,&quot;level&quot;:&quot;ERROR&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;failed to shave yak&quot;,&quot;yak&quot;:3,&quot;error&quot;:&quot;missing yak&quot;},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.822079Z&quot;,&quot;level&quot;:&quot;TRACE&quot;,&quot;fields&quot;:{&quot;yaks_shaved&quot;:2},&quot;target&quot;:&quot;fmt_json::yak_shave&quot;,&quot;spans&quot;:[{&quot;yaks&quot;:3,&quot;name&quot;:&quot;shaving_yaks&quot;}]}
/// {&quot;timestamp&quot;:&quot;2022-02-15T18:47:10.822117Z&quot;,&quot;level&quot;:&quot;INFO&quot;,&quot;fields&quot;:{&quot;message&quot;:&quot;yak shaving completed&quot;,&quot;all_yaks_shaved&quot;:false},&quot;target&quot;:&quot;fmt_json&quot;}
/// </pre>
///
/// # Options
///
/// This formatter exposes additional options to configure the structure of the
/// output JSON objects:
///
/// - [`Json::flatten_event`] can be used to enable flattening event fields into
///   the root
/// - [`Json::with_current_span`] can be used to control logging of the current
///   span
/// - [`Json::with_span_list`] can be used to control logging of the span list
///   object.
///
/// By default, event fields are not flattened, and both current span and span
/// list are logged. These describe the event's ancestry (rather than spans
/// entered on its thread if it has an explicit parent).
/// An application span field named `name` is kept under `fields` so the
/// top-level `name` remains the span's metadata name. If a span also has an
/// application field named `fields`, that field is preserved within this object.
/// Custom field formatters must write a JSON object.
///
/// # Valuable Support
///
/// Experimental support is available for using the [`valuable`] crate to record
/// user-defined values as structured JSON. When the ["valuable" unstable
/// feature][unstable] is enabled, types implementing [`valuable::Valuable`] will
/// be recorded as structured JSON, rather than
/// using their [`std::fmt::Debug`] implementations.
///
/// **Note**: This is an experimental feature. [Unstable features][unstable]
/// must be enabled in order to use `valuable` support.
///
/// [`Json::flatten_event`]: Json::flatten_event()
/// [`Json::with_current_span`]: Json::with_current_span()
/// [`Json::with_span_list`]: Json::with_span_list()
/// [`valuable`]: https://crates.io/crates/valuable
/// [unstable]: crate#unstable-features
/// [`valuable::Valuable`]: https://docs.rs/valuable/latest/valuable/trait.Valuable.html
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct Json {
    pub(crate) flatten_event: bool,
    pub(crate) display_current_span: bool,
    pub(crate) display_span_list: bool,
}

impl Json {
    /// If set to `true`, event fields are flattened into the root object.
    ///
    /// Fields that would collide with emitted metadata (or the reserved
    /// `fields` key) are kept under `fields` instead.
    pub fn flatten_event(&mut self, flatten_event: bool) {
        self.flatten_event = flatten_event;
    }

    /// If set to `false`, events won't contain a field for their direct parent span.
    pub fn with_current_span(&mut self, display_current_span: bool) {
        self.display_current_span = display_current_span;
    }

    /// If set to `false`, events won't contain a list of their parent spans.
    /// Spans are logged in a list from root to leaf.
    pub fn with_span_list(&mut self, display_span_list: bool) {
        self.display_span_list = display_span_list;
    }
}

struct SerializableScope<'borrow, 'ctx, 'lookup, S, N>
where
    S: LookupSpan<'lookup>,
{
    ctx: &'borrow FmtContext<'ctx, S, N>,
    parent: &'borrow SpanRef<'lookup, S>,
    leaf: Option<&'borrow JsonSpan>,
}

impl<S, N> serde::Serialize for SerializableScope<'_, '_, '_, S, N>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
    where
        Ser: serde::Serializer,
    {
        use serde::ser::SerializeSeq;

        let mut serializer = serializer.serialize_seq(None)?;
        for span in self.parent.scope().from_root() {
            if let Some(leaf) = self.leaf.filter(|_| span.id() == self.parent.id()) {
                serializer.serialize_element(leaf)?;
            } else {
                serializer.serialize_element(&JsonSpan::load(self.ctx, &span))?;
            }
        }
        serializer.end()
    }
}

struct JsonSpan {
    name: &'static str,
    fields: Map<String, Value>,
}

impl JsonSpan {
    fn load<S, N>(ctx: &FmtContext<'_, S, N>, span: &SpanRef<'_, S>) -> Self
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
        N: for<'writer> FormatFields<'writer> + 'static,
    {
        let fields = ctx.with_span_fields(span, |fields| {
            fields
                .filter(|fields| !fields.is_empty())
                .map(|fields| serde_json::from_str::<Value>(fields))
        });
        let fields = match fields {
            None => Map::new(),
            Some(Ok(Value::Object(fields))) => fields,
            Some(Ok(value)) => {
                let mut fields = Map::new();
                fields.insert("field".into(), value);
                fields.insert("field_error".into(), "field was not a valid object".into());
                fields
            }
            Some(Err(error)) => {
                let mut fields = Map::new();
                fields.insert("field_error".into(), error.to_string().into());
                fields
            }
        };
        Self {
            name: span.name(),
            fields,
        }
    }
}

impl serde::Serialize for JsonSpan {
    fn serialize<Ser>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error>
    where
        Ser: serde::Serializer,
    {
        let mut serializer = serializer.serialize_map(None)?;
        let mut conflicts = BTreeMap::new();
        let has_name = self.fields.contains_key("name");
        for (key, value) in &self.fields {
            if has_name && matches!(key.as_str(), "name" | "fields") {
                conflicts.insert(key, value);
            } else {
                serializer.serialize_entry(key, value)?;
            }
        }
        if !conflicts.is_empty() {
            serializer.serialize_entry("fields", &conflicts)?;
        }
        serializer.serialize_entry("name", self.name)?;
        serializer.end()
    }
}

// Preserve tracing-serde's default event field types and output order. Only
// colliding values need to be held back from the destination map.
struct FlattenedFields<'a, M> {
    inner: M,
    reserved: &'a [&'static str],
    conflicts: BTreeMap<String, Value>,
}

impl<M: SerializeMap> SerializeMap for FlattenedFields<'_, M> {
    type Ok = M::Ok;
    type Error = M::Error;

    fn serialize_key<T: serde::Serialize + ?Sized>(&mut self, _: &T) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "event fields must serialize as entries",
        ))
    }

    fn serialize_value<T: serde::Serialize + ?Sized>(&mut self, _: &T) -> Result<(), Self::Error> {
        Err(serde::ser::Error::custom(
            "event fields must serialize as entries",
        ))
    }

    fn serialize_entry<K, V>(&mut self, key: &K, value: &V) -> Result<(), Self::Error>
    where
        K: serde::Serialize + ?Sized,
        V: serde::Serialize + ?Sized,
    {
        let key = serde_json::to_value(key).map_err(serde::ser::Error::custom)?;
        let key = match key {
            Value::String(key) => key,
            _ => {
                return Err(serde::ser::Error::custom(
                    "event field name must be a string",
                ))
            }
        };
        if self.reserved.contains(&key.as_str()) {
            let value = serde_json::to_value(value).map_err(serde::ser::Error::custom)?;
            self.conflicts.insert(key, value);
            Ok(())
        } else {
            self.inner.serialize_entry(&key, value)
        }
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()?.end()
    }
}

impl<M: SerializeMap> FlattenedFields<'_, M> {
    fn finish(mut self) -> Result<M, M::Error> {
        if !self.conflicts.is_empty() {
            self.inner.serialize_entry("fields", &self.conflicts)?;
        }
        Ok(self.inner)
    }
}

impl<S, N, T> FormatEvent<S, N> for Format<Json, T>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
    N: for<'writer> FormatFields<'writer> + 'static,
    T: FormatTime,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        self.format_event_with_diagnostic(ctx, writer, event, None)
    }

    fn format_event_error(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
        message: &str,
    ) -> fmt::Result {
        self.format_event_with_diagnostic(ctx, writer, event, Some(message))
    }
}

impl<T: FormatTime> Format<Json, T> {
    fn format_event_with_diagnostic<S, N>(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
        diagnostic: Option<&str>,
    ) -> fmt::Result
    where
        S: Subscriber + for<'lookup> LookupSpan<'lookup>,
        N: for<'writer> FormatFields<'writer> + 'static,
    {
        let timestamp = self.display_timestamp.then(|| {
            let mut value = String::new();
            if self
                .timer
                .format_time(&mut Writer::new(&mut value))
                .is_err()
            {
                value.clear();
                value.push_str("<unknown time>");
            }
            value
        });

        #[cfg(feature = "tracing-log")]
        let normalized_meta = event.normalized_metadata();
        #[cfg(feature = "tracing-log")]
        let meta = normalized_meta.as_ref().unwrap_or_else(|| event.metadata());
        #[cfg(not(feature = "tracing-log"))]
        let meta = event.metadata();

        let parent = if self.format.display_current_span || self.format.display_span_list {
            ctx.parent_span()
        } else {
            None
        };
        let leaf = if self.format.display_current_span {
            parent.as_ref().map(|span| JsonSpan::load(ctx, span))
        } else {
            None
        };
        let thread =
            (self.display_thread_name || self.display_thread_id).then(std::thread::current);
        let has_thread_name = self.display_thread_name
            && (!self.display_thread_id
                || thread.as_ref().and_then(|thread| thread.name()).is_some());
        let filename = if self.display_filename {
            meta.file()
        } else {
            None
        };
        let line_number = if self.display_line_number {
            meta.line()
        } else {
            None
        };

        // JsonFields uses tracing-serde's streaming path for events, preserving
        // its existing field order and representations. Custom formatters may
        // transform/drop fields, but never write arbitrary text into the event.
        // Output that isn't a JSON object is ignored in favor of the event's own fields.
        let event_fields = if let Some(message) = diagnostic {
            // Do not call the formatter that just rejected this event again.
            let mut fields = Map::new();
            fields.insert("message".into(), message.into());
            fields.insert("tracing_subscriber.format_error".into(), Value::Bool(true));
            Some(fields)
        } else if std::any::TypeId::of::<N>() == std::any::TypeId::of::<JsonFields>() {
            None
        } else {
            let mut fields = String::new();
            ctx.format_fields(Writer::new(&mut fields), event)?;
            serde_json::from_str::<Map<String, Value>>(&fields).ok()
        };

        let mut visit = || {
            let mut serializer = Serializer::new(WriteAdaptor::new(&mut writer));

            let mut serializer = serializer.serialize_map(None)?;

            if let Some(timestamp) = &timestamp {
                serializer.serialize_entry("timestamp", timestamp)?;
            }

            if self.display_level {
                serializer.serialize_entry("level", &meta.level().as_serde())?;
            }

            if self.format.flatten_event {
                let keys = [
                    Some("fields"),
                    timestamp.is_some().then_some("timestamp"),
                    self.display_level.then_some("level"),
                    self.display_target.then_some("target"),
                    filename.map(|_| "filename"),
                    line_number.map(|_| "line_number"),
                    leaf.as_ref().map(|_| "span"),
                    (self.format.display_span_list && parent.is_some()).then_some("spans"),
                    has_thread_name.then_some("threadName"),
                    self.display_thread_id.then_some("threadId"),
                ];
                let mut reserved = [""; 10];
                let mut count = 0;
                for key in keys.iter().copied().flatten() {
                    reserved[count] = key;
                    count += 1;
                }

                let mut flattened = FlattenedFields {
                    inner: serializer,
                    reserved: &reserved[..count],
                    conflicts: BTreeMap::new(),
                };
                if let Some(fields) = &event_fields {
                    for (key, value) in fields {
                        flattened.serialize_entry(key, value)?;
                    }
                } else {
                    let mut visitor = tracing_serde::SerdeMapVisitor::new(flattened);
                    event.record(&mut visitor);
                    flattened = visitor.take_serializer()?;
                }
                serializer = flattened.finish()?;
            } else if let Some(fields) = &event_fields {
                serializer.serialize_entry("fields", fields)?;
            } else {
                use tracing_serde::fields::AsMap;
                serializer.serialize_entry("fields", &event.field_map())?;
            }

            if self.display_target {
                serializer.serialize_entry("target", meta.target())?;
            }

            if let Some(filename) = filename {
                serializer.serialize_entry("filename", filename)?;
            }

            if let Some(line_number) = line_number {
                serializer.serialize_entry("line_number", &line_number)?;
            }

            if let Some(leaf) = &leaf {
                serializer.serialize_entry("span", leaf)?;
            }

            if self.format.display_span_list {
                if let Some(parent) = &parent {
                    serializer.serialize_entry(
                        "spans",
                        &SerializableScope {
                            ctx,
                            parent,
                            leaf: leaf.as_ref(),
                        },
                    )?;
                }
            }

            if let Some(thread) = &thread {
                if self.display_thread_name {
                    match thread.name() {
                        Some(name) => serializer.serialize_entry("threadName", name)?,
                        // Fall back to thread ID when the name is absent and
                        // there is no separate thread-ID field.
                        None if !self.display_thread_id => serializer
                            .serialize_entry("threadName", &format_args!("{:?}", thread.id()))?,
                        _ => {}
                    }
                }

                if self.display_thread_id {
                    serializer.serialize_entry("threadId", &format_args!("{:?}", thread.id()))?;
                }
            }

            serializer.end()
        };

        visit().map_err(|_| fmt::Error)?;
        writeln!(writer)
    }
}

impl Default for Json {
    fn default() -> Json {
        Json {
            flatten_event: false,
            display_current_span: true,
            display_span_list: true,
        }
    }
}

/// The JSON [`FormatFields`] implementation.
///
#[derive(Debug)]
pub struct JsonFields {
    // reserve the ability to add fields to this without causing a breaking
    // change in the future.
    _private: (),
}

impl JsonFields {
    /// Returns a new JSON [`FormatFields`] implementation.
    ///
    pub fn new() -> Self {
        Self { _private: () }
    }
}

impl Default for JsonFields {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> FormatFields<'a> for JsonFields {
    /// Format the provided `fields` to the provided `writer`, returning a result.
    fn format_fields<R: RecordFields>(&self, mut writer: Writer<'_>, fields: R) -> fmt::Result {
        let mut v = JsonVisitor::new(&mut writer);
        fields.record(&mut v);
        v.finish()
    }

    /// Record additional field(s) on an existing span.
    ///
    /// Recorded values replace existing values with the same field name.
    fn add_fields(
        &self,
        current: &'a mut FormattedFields<Self>,
        fields: &Record<'_>,
    ) -> fmt::Result {
        if current.is_empty() {
            // If there are no previously recorded fields, we can just reuse the
            // existing string.
            let mut writer = current.as_writer();
            let mut v = JsonVisitor::new(&mut writer);
            fields.record(&mut v);
            v.finish()?;
            return Ok(());
        }

        // If fields were previously recorded on this span, we need to parse
        // the current set of fields as JSON, add the new fields, and
        // re-serialize them. Otherwise, if we just appended the new fields
        // to a previously serialized JSON object, we would end up with
        // malformed JSON.
        //
        // XXX(eliza): this is far from efficient, but unfortunately, it is
        // necessary as long as the JSON formatter is implemented on top of
        // an interface that stores all formatted fields as strings.
        //
        // We should consider reimplementing the JSON formatter as a
        // separate layer, rather than a formatter for the `fmt` layer —
        // then, we could store fields as JSON values, and add to them
        // without having to parse and re-serialize.
        let mut new = String::new();
        let map: BTreeMap<String, Value> = serde_json::from_str(current).map_err(|_| fmt::Error)?;
        let mut v = JsonVisitor::new(&mut new);
        v.values = map
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect();
        fields.record(&mut v);
        v.finish()?;
        current.fields = new;

        Ok(())
    }
}

/// The [visitor] produced by [`JsonFields`]'s [`MakeVisitor`] implementation.
///
/// [visitor]: crate::field::Visit
/// [`MakeVisitor`]: crate::field::MakeVisitor
pub struct JsonVisitor<'a> {
    values: BTreeMap<Cow<'static, str>, Value>,
    writer: &'a mut dyn Write,
}

impl fmt::Debug for JsonVisitor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(format_args!("JsonVisitor {{ values: {:?} }}", self.values))
    }
}

impl<'a> JsonVisitor<'a> {
    /// Returns a new default visitor that formats to the provided `writer`.
    ///
    /// # Arguments
    /// - `writer`: the writer to format to.
    pub fn new(writer: &'a mut dyn Write) -> Self {
        Self {
            values: BTreeMap::new(),
            writer,
        }
    }
}

impl crate::field::VisitFmt for JsonVisitor<'_> {
    fn writer(&mut self) -> &mut dyn fmt::Write {
        self.writer
    }
}

impl crate::field::VisitOutput<fmt::Result> for JsonVisitor<'_> {
    fn finish(self) -> fmt::Result {
        let inner = || {
            let mut serializer = Serializer::new(WriteAdaptor::new(self.writer));
            let mut ser_map = serializer.serialize_map(None)?;

            for (k, v) in self.values {
                ser_map.serialize_entry(&*k, &v)?;
            }

            ser_map.end()
        };

        if inner().is_err() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl field::Visit for JsonVisitor<'_> {
    #[cfg(all(tracing_unstable, feature = "valuable"))]
    fn record_value(&mut self, field: &Field, value: valuable_crate::Value<'_>) {
        let value = match serde_json::to_value(valuable_serde::Serializable::new(value)) {
            Ok(value) => value,
            Err(_e) => {
                #[cfg(debug_assertions)]
                unreachable!(
                    "`valuable::Valuable` implementations should always serialize \
                    successfully, but an error occurred: {}",
                    _e,
                );

                #[cfg(not(debug_assertions))]
                return;
            }
        };

        self.values.insert(json_field_name(field).into(), value);
    }

    /// Visit a double precision floating point value.
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    /// Visit a signed 64-bit integer value.
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    /// Visit an unsigned 64-bit integer value.
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    /// Visit a boolean value.
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    /// Visit a string value.
    fn record_str(&mut self, field: &Field, value: &str) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.values.insert(
            json_field_name(field).into(),
            serde_json::Value::from(value),
        );
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Skip fields that are actually log metadata that have already been handled.
        #[cfg(feature = "tracing-log")]
        if field.name().starts_with("log.") {
            return;
        }
        self.values.insert(
            json_field_name(field).into(),
            Value::String(format!("{value:?}")),
        );
    }
}

fn json_field_name(field: &Field) -> &'static str {
    let name = field.name();
    name.strip_prefix("r#").unwrap_or(name)
}

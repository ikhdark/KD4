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
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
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
        let event_fields = if std::any::TypeId::of::<N>() == std::any::TypeId::of::<JsonFields>() {
            None
        } else {
            let mut fields = String::new();
            ctx.format_fields(Writer::new(&mut fields), event)?;
            Some(serde_json::from_str::<Map<String, Value>>(&fields).map_err(|_| fmt::Error)?)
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

#[cfg(test)]
mod test {
    use super::*;
    use crate::fmt::{format::FmtSpan, test::MockMakeWriter, time::FormatTime, SubscriberBuilder};
    use tracing::{self, subscriber::with_default};

    use std::fmt;

    #[test]
    fn fmt_audit_json_explicit_ancestry_and_lifecycle() {
        let output = MockMakeWriter::default();
        let subscriber = subscriber()
            .with_writer(output.clone())
            .with_span_events(FmtSpan::FULL)
            .without_time()
            .finish();
        with_default(subscriber, || {
            let root = tracing::info_span!(parent: None, "root", identity = "R");
            let child = tracing::info_span!(parent: &root, "child", identity = "B");
            let ambient = tracing::info_span!(parent: None, "ambient", identity = "A");
            let _entered = ambient.enter();
            let json = output.get_string();
            let new = json
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|event| event["span"]["identity"] == "B")
                .unwrap();
            assert_eq!(new["fields"]["message"], "new");
            assert_eq!(new["spans"][0]["identity"], "R");
            assert_eq!(new["spans"][1], new["span"]);

            tracing::info!(parent: None, "detached");
            let detached = parse_as_json(&output);
            assert_eq!(detached["fields"]["message"], "detached");
            assert!(detached.get("span").is_none());
            assert!(detached.get("spans").is_none());

            tracing::info!("ambient");
            let contextual = parse_as_json(&output);
            assert_eq!(contextual["span"]["identity"], "A");
            assert_eq!(contextual["spans"][0], contextual["span"]);

            tracing::info!(parent: &child, "explicit");
            let explicit = parse_as_json(&output);
            assert_eq!(explicit["span"]["identity"], "B");
            assert_eq!(explicit["spans"][0]["identity"], "R");
            assert_eq!(explicit["spans"][1], explicit["span"]);

            let entered = child.enter();
            let _ = output.get_string();
            drop(entered);
            let exit = parse_as_json(&output);
            assert_eq!(exit["fields"]["message"], "exit");
            assert_eq!(exit["spans"][0]["identity"], "R");
            assert_eq!(exit["spans"][1], exit["span"]);
            drop(child);
            let close = parse_as_json(&output);
            assert_eq!(close["fields"]["message"], "close");
            assert_eq!(close["spans"][0]["identity"], "R");
            assert_eq!(close["spans"][1], close["span"]);
        });
    }

    #[test]
    fn fmt_audit_json_span_updates_escaped_and_raw_keys() {
        let output = MockMakeWriter::default();
        let subscriber = subscriber()
            .with_writer(output.clone())
            .without_time()
            .finish();
        with_default(subscriber, || {
            let span = tracing::info_span!(
                "keys",
                "back\\slash" = 1,
                "quo\"te" = 2,
                "new\nline" = 3,
                "été" = 4,
                "r#type" = 5,
                "r#match" = ?6,
                plain = field::Empty
            );
            let _entered = span.enter();
            span.record("plain", 7);
            span.record("r#type", field::debug(8));
            span.record("r#match", 9);
            tracing::info!("recorded");
            let event = parse_as_json(&output);
            let value = &event["span"];
            assert_eq!(value["back\\slash"], 1);
            assert_eq!(value["quo\"te"], 2);
            assert_eq!(value["new\nline"], 3);
            assert_eq!(value["été"], 4);
            assert_eq!(value["plain"], 7);
            assert_eq!(value["type"], "8");
            assert_eq!(value["match"], 9);
            assert!(value.get("r#type").is_none());
            assert!(value.get("r#match").is_none());
        });
    }

    #[test]
    fn fmt_audit_json_metadata_collisions_preserve_both_values() {
        let output = MockMakeWriter::default();
        let subscriber = subscriber()
            .with_writer(output.clone())
            .without_time()
            .with_span_list(false)
            .flatten_event(true)
            .finish();
        with_default(subscriber, || {
            let span =
                tracing::info_span!("span metadata", name = "user name", fields = "user fields");
            let _entered = span.enter();
            tracing::info!(target: "metadata target", level = "user level",
                target = "user target", fields = "user event fields", ordinary = 1);
        });
        let raw = output.get_string();
        let object: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(object["level"], "INFO");
        assert_eq!(object["target"], "metadata target");
        assert_eq!(object["fields"]["level"], "user level");
        assert_eq!(object["fields"]["target"], "user target");
        assert_eq!(object["fields"]["fields"], "user event fields");
        assert_eq!(object["ordinary"], 1);
        assert_eq!(object["span"]["name"], "span metadata");
        assert_eq!(object["span"]["fields"]["name"], "user name");
        assert_eq!(object["span"]["fields"]["fields"], "user fields");
        for entry in [
            r#""level":"user level""#,
            r#""level":"INFO""#,
            r#""target":"user target""#,
            r#""target":"metadata target""#,
            r#""name":"user name""#,
            r#""name":"span metadata""#,
        ] {
            assert_eq!(raw.matches(entry).count(), 1, "{raw}");
        }
    }

    #[test]
    fn fmt_audit_json_failed_or_disabled_timer_never_discards_the_event() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct FailingTimer(Arc<AtomicUsize>);
        impl FormatTime for FailingTimer {
            fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
                self.0.fetch_add(1, Ordering::Relaxed);
                w.write_str("partial time")?;
                Err(fmt::Error)
            }
        }

        let writer = MockMakeWriter::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let disabled = subscriber()
            .with_writer(writer.clone())
            .without_time()
            .with_timer(FailingTimer(calls.clone()))
            .finish();
        with_default(disabled, || tracing::info!(known = 37, "disabled"));
        let no_time = parse_as_json(&writer);
        assert_eq!(no_time["fields"]["known"], 37);
        assert!(no_time.get("timestamp").is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let enabled = subscriber()
            .with_writer(writer.clone())
            .with_timer(FailingTimer(calls.clone()))
            .finish();
        with_default(enabled, || tracing::info!(known = 64, "enabled"));
        let time = parse_as_json(&writer);
        assert_eq!(time["fields"]["known"], 64);
        assert_eq!(time["timestamp"], "<unknown time>");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn fmt_audit_json_span_writer_failure_is_returned() {
        use crate::layer::Layer as _;
        use crate::Registry;

        struct RejectSpan(bool);
        impl Write for RejectSpan {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                if text == "span" && !self.0 {
                    self.0 = true;
                    Err(fmt::Error)
                } else {
                    Ok(())
                }
            }
        }

        struct Check;
        impl FormatEvent<Registry, JsonFields> for Check {
            fn format_event(
                &self,
                ctx: &FmtContext<'_, Registry, JsonFields>,
                _: Writer<'_>,
                event: &Event<'_>,
            ) -> fmt::Result {
                let json = Format::default().json().without_time();
                let mut writer = RejectSpan(false);
                let result = json.format_event(ctx, Writer::new(&mut writer), event);
                assert!(writer.0);
                assert!(result.is_err());
                Ok(())
            }
        }

        let subscriber = crate::fmt::layer()
            .fmt_fields(JsonFields::new())
            .event_format(Check)
            .with_subscriber(Registry::default());
        with_default(subscriber, || {
            let span = tracing::info_span!("writer_failure");
            let _entered = span.enter();
            tracing::info!("check writer propagation");
        });
    }

    #[test]
    fn fmt_audit_json_custom_fields_transform_span_and_event() {
        struct Custom;
        impl<'a> FormatFields<'a> for Custom {
            fn format_fields<R: RecordFields>(&self, mut writer: Writer<'a>, _: R) -> fmt::Result {
                writer.write_str(r#"{"redacted":true}"#)
            }
        }

        let writer = MockMakeWriter::default();
        let subscriber = subscriber()
            .fmt_fields(Custom)
            .with_writer(writer.clone())
            .without_time()
            .finish();
        with_default(subscriber, || {
            let span = tracing::info_span!("user", secret = "span");
            let _entered = span.enter();
            tracing::info!(secret = "event");
        });
        let output = parse_as_json(&writer);
        assert_eq!(output["fields"], serde_json::json!({"redacted": true}));
        assert_eq!(
            output["span"],
            serde_json::json!({"redacted": true, "name": "user"})
        );
    }

    struct MockTime;
    impl FormatTime for MockTime {
        fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
            write!(w, "fake time")
        }
    }

    fn subscriber() -> SubscriberBuilder<JsonFields, Format<Json>> {
        SubscriberBuilder::default().json()
    }

    #[test]
    fn json() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":42,\"name\":\"json_span\",\"number\":3,\"slice\":[97,98,99]},\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3,\"slice\":[97,98,99]}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            let span = tracing::span!(
                tracing::Level::INFO,
                "json_span",
                answer = 42,
                number = 3,
                slice = &b"abc"[..]
            );
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_filename() {
        let current_path = file!().replace('\\', "\\\\");
        let expected =
            &format!("{}{}{}",
                    "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":42,\"name\":\"json_span\",\"number\":3},\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"filename\":\"",
                    current_path,
                    "\",\"fields\":{\"message\":\"some json test\"}}\n");
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_file(true)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_line_number() {
        let expected =
            "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":42,\"name\":\"json_span\",\"number\":3},\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"line_number\":42,\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_line_number(true)
            .with_span_list(true);
        test_json_with_line_number(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_flattened_event() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":42,\"name\":\"json_span\",\"number\":3},\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"message\":\"some json test\"}\n";

        let subscriber = subscriber()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_disabled_current_span_event() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(false)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_disabled_span_list_event() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":42,\"name\":\"json_span\",\"number\":3},\"target\":\"tracing_subscriber::fmt::format::json::test\",\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(false);
        test_json(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_nested_span() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"span\":{\"answer\":43,\"name\":\"nested_json_span\",\"number\":4},\"spans\":[{\"answer\":42,\"name\":\"json_span\",\"number\":3},{\"answer\":43,\"name\":\"nested_json_span\",\"number\":4}],\"target\":\"tracing_subscriber::fmt::format::json::test\",\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            let span = tracing::span!(tracing::Level::INFO, "json_span", answer = 42, number = 3);
            let _guard = span.enter();
            let span = tracing::span!(
                tracing::Level::INFO,
                "nested_json_span",
                answer = 43,
                number = 4
            );
            let _guard = span.enter();
            tracing::info!("some json test");
        });
    }

    #[test]
    fn json_no_span() {
        let expected =
        "{\"timestamp\":\"fake time\",\"level\":\"INFO\",\"target\":\"tracing_subscriber::fmt::format::json::test\",\"fields\":{\"message\":\"some json test\"}}\n";
        let subscriber = subscriber()
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(true);
        test_json(expected, subscriber, || {
            tracing::info!("some json test");
        });
    }

    #[test]
    fn record_works() {
        // This test reproduces issue #707, where using `Span::record` causes
        // any events inside the span to be ignored.

        let make_writer = MockMakeWriter::default();
        let subscriber = crate::fmt()
            .json()
            .with_writer(make_writer.clone())
            .finish();

        with_default(subscriber, || {
            tracing::info!("an event outside the root span");
            assert_eq!(
                parse_as_json(&make_writer)["fields"]["message"],
                "an event outside the root span"
            );

            let span = tracing::info_span!("the span", na = tracing::field::Empty);
            span.record("na", "value");
            let _enter = span.enter();

            tracing::info!("an event inside the root span");
            assert_eq!(
                parse_as_json(&make_writer)["fields"]["message"],
                "an event inside the root span"
            );
        });
    }

    #[test]
    fn json_span_event_show_correct_context() {
        let buffer = MockMakeWriter::default();
        let subscriber = subscriber()
            .with_writer(buffer.clone())
            .flatten_event(false)
            .with_current_span(true)
            .with_span_list(false)
            .with_span_events(FmtSpan::FULL)
            .finish();

        with_default(subscriber, || {
            let context = "parent";
            let parent_span = tracing::info_span!("parent_span", context);

            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "new");
            assert_eq!(event["span"]["context"], "parent");

            let _parent_enter = parent_span.enter();
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "enter");
            assert_eq!(event["span"]["context"], "parent");

            let context = "child";
            let child_span = tracing::info_span!("child_span", context);
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "new");
            assert_eq!(event["span"]["context"], "child");

            let _child_enter = child_span.enter();
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "enter");
            assert_eq!(event["span"]["context"], "child");

            drop(_child_enter);
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "exit");
            assert_eq!(event["span"]["context"], "child");

            drop(child_span);
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "close");
            assert_eq!(event["span"]["context"], "child");

            drop(_parent_enter);
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "exit");
            assert_eq!(event["span"]["context"], "parent");

            drop(parent_span);
            let event = parse_as_json(&buffer);
            assert_eq!(event["fields"]["message"], "close");
            assert_eq!(event["span"]["context"], "parent");
        });
    }

    #[test]
    fn json_span_event_with_no_fields() {
        // Check span events serialize correctly.
        // Discussion: https://github.com/tokio-rs/tracing/issues/829#issuecomment-661984255
        let buffer = MockMakeWriter::default();
        let subscriber = subscriber()
            .with_writer(buffer.clone())
            .flatten_event(false)
            .with_current_span(false)
            .with_span_list(false)
            .with_span_events(FmtSpan::FULL)
            .finish();

        with_default(subscriber, || {
            let span = tracing::info_span!("valid_json");
            assert_eq!(parse_as_json(&buffer)["fields"]["message"], "new");

            let _enter = span.enter();
            assert_eq!(parse_as_json(&buffer)["fields"]["message"], "enter");

            drop(_enter);
            assert_eq!(parse_as_json(&buffer)["fields"]["message"], "exit");

            drop(span);
            assert_eq!(parse_as_json(&buffer)["fields"]["message"], "close");
        });
    }

    fn parse_as_json(buffer: &MockMakeWriter) -> serde_json::Value {
        let buf = String::from_utf8(buffer.buf().to_vec()).unwrap();
        let json = buf
            .lines()
            .last()
            .expect("expected at least one line to be written!");
        match serde_json::from_str(json) {
            Ok(v) => v,
            Err(e) => panic!(
                "assertion failed: JSON shouldn't be malformed\n  error: {}\n  json: {}",
                e, json
            ),
        }
    }

    fn test_json<T>(
        expected: &str,
        builder: crate::fmt::SubscriberBuilder<JsonFields, Format<Json>>,
        producer: impl FnOnce() -> T,
    ) {
        let make_writer = MockMakeWriter::default();
        let subscriber = builder
            .with_writer(make_writer.clone())
            .with_timer(MockTime)
            .finish();

        with_default(subscriber, producer);

        let buf = make_writer.buf();
        let actual = std::str::from_utf8(&buf[..]).unwrap();
        assert_eq!(
            serde_json::from_str::<std::collections::HashMap<&str, serde_json::Value>>(expected)
                .unwrap(),
            serde_json::from_str(actual).unwrap()
        );
    }

    fn test_json_with_line_number<T>(
        expected: &str,
        builder: crate::fmt::SubscriberBuilder<JsonFields, Format<Json>>,
        producer: impl FnOnce() -> T,
    ) {
        let make_writer = MockMakeWriter::default();
        let subscriber = builder
            .with_writer(make_writer.clone())
            .with_timer(MockTime)
            .finish();

        with_default(subscriber, producer);

        let buf = make_writer.buf();
        let actual = std::str::from_utf8(&buf[..]).unwrap();
        let mut expected =
            serde_json::from_str::<std::collections::HashMap<&str, serde_json::Value>>(expected)
                .unwrap();
        let expect_line_number = expected.remove("line_number").is_some();
        let mut actual: std::collections::HashMap<&str, serde_json::Value> =
            serde_json::from_str(actual).unwrap();
        let line_number = actual.remove("line_number");
        if expect_line_number {
            assert_eq!(line_number.map(|x| x.is_number()), Some(true));
        } else {
            assert!(line_number.is_none());
        }
        assert_eq!(actual, expected);
    }
}

//! multipart/form-data
use std::borrow::Cow;
use std::fmt;

#[cfg(feature = "stream")]
use std::io;
#[cfg(feature = "stream")]
use std::path::Path;

use bytes::Bytes;
use mime_guess::Mime;
use percent_encoding::{self, AsciiSet, NON_ALPHANUMERIC};
#[cfg(feature = "stream")]
use tokio::fs::File;

use futures_core::Stream;
use futures_util::{future, stream, StreamExt};
use http_body_util::BodyExt;

use super::Body;
use crate::header::HeaderMap;

/// An async multipart/form-data request.
pub struct Form {
    inner: FormParts<Part>,
}

/// A field in a multipart form.
pub struct Part {
    meta: PartMetadata,
    value: Body,
    body_length: Option<u64>,
}

pub(crate) struct FormParts<P> {
    pub(crate) boundary: String,
    pub(crate) computed_headers: Vec<Vec<u8>>,
    pub(crate) fields: Vec<(Cow<'static, str>, P)>,
    pub(crate) percent_encoding: PercentEncoding,
}

pub(crate) struct PartMetadata {
    mime: Option<Mime>,
    file_name: Option<Cow<'static, str>>,
    pub(crate) headers: HeaderMap,
}

pub(crate) trait PartProps {
    fn value_len(&self) -> Option<u64>;
    fn metadata(&self) -> &PartMetadata;
}

// ===== impl Form =====

impl Default for Form {
    fn default() -> Self {
        Self::new()
    }
}

impl Form {
    /// Creates a new async Form without any content.
    pub fn new() -> Form {
        Form {
            inner: FormParts::new(),
        }
    }

    /// Get the boundary that this form will use.
    #[inline]
    pub fn boundary(&self) -> &str {
        self.inner.boundary()
    }

    /// Add a data field with supplied name and value.
    ///
    /// # Examples
    ///
    /// ```
    /// let form = reqwest::multipart::Form::new()
    ///     .text("username", "seanmonstar")
    ///     .text("password", "secret");
    /// ```
    pub fn text<T, U>(self, name: T, value: U) -> Form
    where
        T: Into<Cow<'static, str>>,
        U: Into<Cow<'static, str>>,
    {
        self.part(name, Part::text(value))
    }

    /// Adds a file field.
    ///
    /// The path will be used to try to guess the filename and mime.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn run() -> std::io::Result<()> {
    /// let form = reqwest::multipart::Form::new()
    ///     .file("key", "/path/to/file").await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Errors when the file cannot be opened.
    #[cfg(feature = "stream")]
    #[cfg_attr(docsrs, doc(cfg(feature = "stream")))]
    pub async fn file<T, U>(self, name: T, path: U) -> io::Result<Form>
    where
        T: Into<Cow<'static, str>>,
        U: AsRef<Path>,
    {
        Ok(self.part(name, Part::file(path).await?))
    }

    /// Adds a customized Part.
    pub fn part<T>(self, name: T, part: Part) -> Form
    where
        T: Into<Cow<'static, str>>,
    {
        self.with_inner(move |inner| inner.part(name, part))
    }

    /// Configure this `Form` to percent-encode using the `path-segment` rules.
    pub fn percent_encode_path_segment(self) -> Form {
        self.with_inner(|inner| inner.percent_encode_path_segment())
    }

    /// Configure this `Form` to percent-encode using the `attr-char` rules.
    pub fn percent_encode_attr_chars(self) -> Form {
        self.with_inner(|inner| inner.percent_encode_attr_chars())
    }

    /// Skip optional percent-encoding of field names. Quoted parameter syntax
    /// and control bytes are still escaped.
    pub fn percent_encode_noop(self) -> Form {
        self.with_inner(|inner| inner.percent_encode_noop())
    }

    /// Consume this instance and transform into an instance of Body for use in a request.
    pub(crate) fn stream(self) -> Body {
        Body::stream(self.into_stream())
    }

    /// Produce a stream of the bytes in this `Form`, consuming it.
    pub fn into_stream(self) -> impl Stream<Item = Result<Bytes, crate::Error>> + Send + Sync {
        let FormParts {
            boundary,
            computed_headers,
            fields,
            percent_encoding,
        } = self.inner;
        let opening: Bytes = format!("--{boundary}\r\n").into();
        let closing: Bytes = format!("--{boundary}--\r\n").into();
        let mut computed_headers = computed_headers.into_iter();

        stream::iter(fields)
            .map(move |(name, part)| {
                let boundary = stream::once(future::ready(Ok(opening.clone())));
                let mut header = computed_headers
                    .next()
                    .unwrap_or_else(|| percent_encoding.encode_headers(&name, &part.meta));
                header.extend_from_slice(b"\r\n\r\n");
                boundary
                    .chain(stream::once(future::ready(Ok(header.into()))))
                    .chain(part.value.into_data_stream())
                    .chain(stream::once(future::ready(Ok(Bytes::from_static(b"\r\n")))))
            })
            .flatten()
            .chain(stream::once(future::ready(Ok(closing))))
    }

    pub(crate) fn compute_length(&mut self) -> Option<u64> {
        self.inner.compute_length()
    }

    fn with_inner<F>(self, func: F) -> Self
    where
        F: FnOnce(FormParts<Part>) -> FormParts<Part>,
    {
        Form {
            inner: func(self.inner),
        }
    }
}

impl fmt::Debug for Form {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.inner.fmt_fields("Form", f)
    }
}

// ===== impl Part =====

impl Part {
    /// Makes a text parameter.
    pub fn text<T>(value: T) -> Part
    where
        T: Into<Cow<'static, str>>,
    {
        let body = match value.into() {
            Cow::Borrowed(slice) => Body::from(slice),
            Cow::Owned(string) => Body::from(string),
        };
        Part::new(body, None)
    }

    /// Makes a new parameter from arbitrary bytes.
    pub fn bytes<T>(value: T) -> Part
    where
        T: Into<Cow<'static, [u8]>>,
    {
        let body = match value.into() {
            Cow::Borrowed(slice) => Body::from(slice),
            Cow::Owned(vec) => Body::from(vec),
        };
        Part::new(body, None)
    }

    /// Makes a new parameter from an arbitrary stream.
    pub fn stream<T: Into<Body>>(value: T) -> Part {
        Part::new(value.into(), None)
    }

    /// Makes a new parameter from an arbitrary stream with a known length. This is particularly
    /// useful when adding something like file contents as a stream, where you can know the content
    /// length beforehand.
    pub fn stream_with_length<T: Into<Body>>(value: T, length: u64) -> Part {
        Part::new(value.into(), Some(length))
    }

    /// Makes a file parameter. Sources without a reliable metadata length are
    /// streamed without declaring a part length.
    ///
    /// # Errors
    ///
    /// Errors when the file cannot be opened.
    #[cfg(feature = "stream")]
    #[cfg_attr(docsrs, doc(cfg(feature = "stream")))]
    pub async fn file<T: AsRef<Path>>(path: T) -> io::Result<Part> {
        let path = path.as_ref();
        let file_name = path
            .file_name()
            .map(|filename| filename.to_string_lossy().into_owned());
        let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
        let mime = mime_guess::from_ext(ext).first_or_octet_stream();
        let file = File::open(path).await?;
        // Some readable filesystem sources report a zero or non-file size.
        let len = file
            .metadata()
            .await
            .ok()
            .filter(|m| m.is_file() && m.len() != 0)
            .map(|m| m.len());
        let field = match len {
            Some(len) => Part::stream_with_length(file, len),
            None => Part::stream(file),
        }
        .mime(mime);

        Ok(if let Some(file_name) = file_name {
            field.file_name(file_name)
        } else {
            field
        })
    }

    fn new(value: Body, body_length: Option<u64>) -> Part {
        Part {
            meta: PartMetadata::new(),
            value,
            body_length,
        }
    }

    /// Tries to set the mime of this part.
    pub fn mime_str(self, mime: &str) -> crate::Result<Part> {
        Ok(self.mime(mime.parse().map_err(crate::error::builder)?))
    }

    // Re-export when mime 0.4 is available, with split MediaType/MediaRange.
    fn mime(self, mime: Mime) -> Part {
        self.with_inner(move |inner| inner.mime(mime))
    }

    /// Sets the filename, builder style.
    pub fn file_name<T>(self, filename: T) -> Part
    where
        T: Into<Cow<'static, str>>,
    {
        self.with_inner(move |inner| inner.file_name(filename))
    }

    /// Sets custom headers for the part.
    pub fn headers(self, headers: HeaderMap) -> Part {
        self.with_inner(move |inner| inner.headers(headers))
    }

    fn with_inner<F>(self, func: F) -> Self
    where
        F: FnOnce(PartMetadata) -> PartMetadata,
    {
        Part {
            meta: func(self.meta),
            ..self
        }
    }
}

impl fmt::Debug for Part {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut dbg = f.debug_struct("Part");
        dbg.field("value", &self.value);
        self.meta.fmt_fields(&mut dbg);
        dbg.finish()
    }
}

impl PartProps for Part {
    fn value_len(&self) -> Option<u64> {
        if self.body_length.is_some() {
            self.body_length
        } else {
            self.value.content_length()
        }
    }

    fn metadata(&self) -> &PartMetadata {
        &self.meta
    }
}

// ===== impl FormParts =====

impl<P: PartProps> FormParts<P> {
    pub(crate) fn new() -> Self {
        FormParts {
            boundary: gen_boundary(),
            computed_headers: Vec::new(),
            fields: Vec::new(),
            percent_encoding: PercentEncoding::FormData,
        }
    }

    pub(crate) fn boundary(&self) -> &str {
        &self.boundary
    }

    /// Adds a customized Part.
    pub(crate) fn part<T>(mut self, name: T, part: P) -> Self
    where
        T: Into<Cow<'static, str>>,
    {
        self.fields.push((name.into(), part));
        self
    }

    /// Configure this `Form` to percent-encode using the `path-segment` rules.
    pub(crate) fn percent_encode_path_segment(mut self) -> Self {
        self.computed_headers.clear();
        self.percent_encoding = PercentEncoding::PathSegment;
        self
    }

    /// Configure this `Form` to percent-encode using the `attr-char` rules.
    pub(crate) fn percent_encode_attr_chars(mut self) -> Self {
        self.computed_headers.clear();
        self.percent_encoding = PercentEncoding::AttrChar;
        self
    }

    /// Configure this `Form` to skip percent-encoding
    pub(crate) fn percent_encode_noop(mut self) -> Self {
        self.computed_headers.clear();
        self.percent_encoding = PercentEncoding::NoOp;
        self
    }

    // Compute wire length when all parts have a known length. Cache each
    // visited header, including when a later part prevents an exact size.
    pub(crate) fn compute_length(&mut self) -> Option<u64> {
        let boundary_len = self.boundary.len() as u64;
        let mut length = boundary_len.checked_add(6)?; // --{boundary}--\r\n
        let framing = boundary_len.checked_add(10)?; // --{boundary}\r\n + \r\n\r\n + \r\n
        for (index, (name, field)) in self.fields.iter().enumerate() {
            let value_len = field.value_len()?;
            if index == self.computed_headers.len() {
                self.computed_headers
                    .push(self.percent_encoding.encode_headers(name, field.metadata()));
            }
            length = length
                .checked_add(framing)?
                .checked_add(self.computed_headers[index].len() as u64)?
                .checked_add(value_len)?;
        }
        Some(length)
    }
}

impl<P: fmt::Debug> FormParts<P> {
    pub(crate) fn fmt_fields(&self, ty_name: &'static str, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct(ty_name)
            .field("boundary", &self.boundary)
            .field("parts", &self.fields)
            .finish()
    }
}

// ===== impl PartMetadata =====

impl PartMetadata {
    pub(crate) fn new() -> Self {
        PartMetadata {
            mime: None,
            file_name: None,
            headers: HeaderMap::default(),
        }
    }

    pub(crate) fn mime(mut self, mime: Mime) -> Self {
        self.mime = Some(mime);
        self
    }

    pub(crate) fn file_name<T>(mut self, filename: T) -> Self
    where
        T: Into<Cow<'static, str>>,
    {
        self.file_name = Some(filename.into());
        self
    }

    pub(crate) fn headers<T>(mut self, headers: T) -> Self
    where
        T: Into<HeaderMap>,
    {
        self.headers = headers.into();
        self
    }
}

impl PartMetadata {
    pub(crate) fn fmt_fields<'f, 'fa, 'fb>(
        &self,
        debug_struct: &'f mut fmt::DebugStruct<'fa, 'fb>,
    ) -> &'f mut fmt::DebugStruct<'fa, 'fb> {
        debug_struct
            .field("mime", &self.mime)
            .field("file_name", &self.file_name)
            .field("headers", &self.headers)
    }
}

// https://url.spec.whatwg.org/#fragment-percent-encode-set
const FRAGMENT_ENCODE_SET: &AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'`');

// https://url.spec.whatwg.org/#path-percent-encode-set
const PATH_ENCODE_SET: &AsciiSet = &FRAGMENT_ENCODE_SET.add(b'#').add(b'?').add(b'{').add(b'}');

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &PATH_ENCODE_SET.add(b'/').add(b'%');

// https://tools.ietf.org/html/rfc8187#section-3.2.1
const ATTR_CHAR_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

pub(crate) enum PercentEncoding {
    FormData,
    PathSegment,
    AttrChar,
    NoOp,
}

impl PercentEncoding {
    pub(crate) fn encode_headers(&self, name: &str, field: &PartMetadata) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"Content-Disposition: form-data; name=\"");
        append_quoted_parameter(&mut buf, &self.percent_encode(name));
        buf.push(b'"');

        // RFC 7578 uses the ordinary filename parameter, not filename*.
        if let Some(filename) = &field.file_name {
            buf.extend_from_slice(b"; filename=\"");
            append_quoted_parameter(&mut buf, filename);
            buf.push(b'"');
        }

        if let Some(mime) = &field.mime {
            buf.extend_from_slice(b"\r\nContent-Type: ");
            buf.extend_from_slice(mime.as_ref().as_bytes());
        }

        for (k, v) in field.headers.iter() {
            buf.extend_from_slice(b"\r\n");
            buf.extend_from_slice(k.as_str().as_bytes());
            buf.extend_from_slice(b": ");
            buf.extend_from_slice(v.as_bytes());
        }
        buf
    }

    fn percent_encode<'a>(&self, value: &'a str) -> Cow<'a, str> {
        use percent_encoding::utf8_percent_encode as percent_encode;

        match self {
            Self::PathSegment => percent_encode(value, PATH_SEGMENT_ENCODE_SET).into(),
            Self::AttrChar => percent_encode(value, ATTR_CHAR_ENCODE_SET).into(),
            Self::FormData | Self::NoOp => value.into(),
        }
    }
}

// Quoted-pair escapes preserve literal quotes and backslashes. Control bytes
// must not appear in the header, even when optional percent-encoding is off.
fn append_quoted_parameter(buf: &mut Vec<u8>, value: &str) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        match byte {
            b'"' | b'\\' => buf.extend_from_slice(&[b'\\', byte]),
            0..=31 | 127 => {
                buf.extend_from_slice(&[b'%', HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]])
            }
            _ => buf.push(byte),
        }
    }
}

fn gen_boundary() -> String {
    use crate::util::fast_random as random;

    let a = random();
    let b = random();
    let c = random();
    let d = random();

    format!("{a:016x}-{b:016x}-{c:016x}-{d:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wire(form: Form) -> Vec<u8> {
        let mut bytes = Vec::new();
        let stream = form.into_stream();
        futures_util::pin_mut!(stream);
        while let Some(frame) = stream.next().await {
            bytes.extend_from_slice(&frame.unwrap());
        }
        bytes
    }

    #[tokio::test]
    async fn audited_multipart_encodes_quoted_names_and_filenames() {
        let name = "a b; 'café'\\item\"";
        let filename = "a\\b\"c\r\nd";
        let part = || Part::text("payload").file_name(filename);
        let mut form = Form::new().part(name, part());
        let boundary = form.boundary().to_owned();
        let length = form.compute_length().unwrap();
        let bytes = wire(form).await;
        assert_eq!(bytes.len() as u64, length);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"a b; 'café'\\\\item\\\"\"; filename=\"a\\\\b\\\"c%0D%0Ad\"\r\n\r\npayload\r\n--{boundary}--\r\n",
            ),
        );

        let form = Form::new().percent_encode_noop().part("one\r\ntwo", part());
        let body = String::from_utf8(wire(form).await).unwrap();
        assert!(body.contains("name=\"one%0D%0Atwo\""));
        for (form, name) in [
            (Form::new().percent_encode_path_segment(), "café part;1"),
            (Form::new().percent_encode_attr_chars(), "café part;1"),
        ] {
            let body = String::from_utf8(wire(form.part(name, part())).await).unwrap();
            assert!(body.contains("name=\"caf%C3%A9%20part"));
            assert!(!body.contains("name*="));
        }
    }

    #[tokio::test]
    async fn audited_multipart_empty_and_large_streams() {
        let mut empty = Form::new();
        let end = format!("--{}--\r\n", empty.boundary());
        assert_eq!(empty.compute_length(), Some(end.len() as u64));
        assert_eq!(wire(empty).await, end.as_bytes());

        let build =
            |count| (0..count).fold(Form::new(), |form, i| form.text(format!("field{i}"), "x"));
        for count in [100, 1_000, 10_000] {
            let mut form = build(count);
            let length = form.compute_length().unwrap();
            let end = format!("--{}--\r\n", form.boundary());
            let bytes = wire(form).await;
            assert_eq!(bytes.len() as u64, length);
            assert!(bytes.ends_with(end.as_bytes()));
            assert_eq!(
                bytes
                    .windows(b"name=".len())
                    .filter(|w| *w == b"name=")
                    .count(),
                count
            );
        }
        drop(build(10_000).into_stream());
    }

    #[tokio::test]
    async fn audited_multipart_reuses_cached_headers_and_rejects_length_overflow() {
        let unknown = Body::stream(stream::empty::<crate::Result<Bytes>>());
        let mut cached = Form::new().text("x", "a").part("y", Part::stream(unknown));
        assert_eq!(cached.compute_length(), None);
        assert_eq!(cached.compute_length(), None);
        assert_eq!(cached.inner.computed_headers.len(), 1);
        let cached_header = &mut cached.inner.computed_headers[0];
        let name = cached_header.iter().position(|b| *b == b'x').unwrap();
        cached_header[name] = b'z';
        let bytes = wire(cached).await;
        let text = std::str::from_utf8(&bytes).unwrap();
        assert!(text.contains("name=\"z\""));
        assert!(text.contains("name=\"y\""));

        let sized = |length| Part::stream_with_length(Body::empty(), length);
        let mut form = Form::new().part("x", sized(0));
        let overhead = form.compute_length().unwrap();
        assert_eq!(
            Form::new()
                .part("x", sized(u64::MAX - overhead))
                .compute_length(),
            Some(u64::MAX)
        );
        assert_eq!(
            Form::new()
                .part("x", sized(u64::MAX - overhead + 1))
                .compute_length(),
            None
        );
        assert_eq!(
            Form::new()
                .part("x", sized(u64::MAX / 2))
                .part("y", sized(u64::MAX / 2))
                .compute_length(),
            None
        );
    }

    #[cfg(feature = "stream")]
    #[tokio::test]
    async fn audited_multipart_file_distinguishes_unknown_and_known_sizes() {
        struct RemoveFile(std::path::PathBuf);

        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let path = std::env::temp_dir().join(format!("reqwest-multipart-{}.txt", gen_boundary()));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let path = RemoveFile(path);
        drop(file);

        let part = Part::file(&path.0).await.unwrap();
        assert_eq!(part.value_len(), None);
        let mut form = Form::new().part("file", part);
        assert_eq!(form.compute_length(), None);
        assert!(wire(form).await.windows(4).any(|b| b == b"\r\n\r\n"));

        tokio::fs::write(&path.0, b"payload").await.unwrap();
        let part = Part::file(&path.0).await.unwrap();
        assert_eq!(part.value_len(), Some(7));
        let mut form = Form::new().part("file", part);
        let length = form.compute_length().unwrap();
        let bytes = wire(form).await;
        assert_eq!(bytes.len() as u64, length);
        assert!(bytes.windows(7).any(|b| b == b"payload"));
    }
}

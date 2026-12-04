//! multipart/form-data
use std::borrow::Cow;
use std::fmt;

use http::header::CONTENT_TYPE;
use http::HeaderMap;
use mime_guess::Mime;
use web_sys::FormData;

use super::Body;

/// An async multipart/form-data request.
pub struct Form {
    inner: FormParts<Part>,
}

/// A field in a multipart form.
pub struct Part {
    meta: PartMetadata,
    value: Body,
}

pub(crate) struct FormParts<P> {
    pub(crate) fields: Vec<(Cow<'static, str>, P)>,
}

pub(crate) struct PartMetadata {
    mime: Option<Mime>,
    file_name: Option<Cow<'static, str>>,
    pub(crate) headers: HeaderMap,
}

pub(crate) trait PartProps {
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

    /// Adds a customized Part.
    pub fn part<T>(self, name: T, part: Part) -> Form
    where
        T: Into<Cow<'static, str>>,
    {
        self.with_inner(move |inner| inner.part(name, part))
    }

    fn with_inner<F>(self, func: F) -> Self
    where
        F: FnOnce(FormParts<Part>) -> FormParts<Part>,
    {
        Form {
            inner: func(self.inner),
        }
    }

    pub(crate) fn to_form_data(&self) -> crate::Result<FormData> {
        let form = FormData::new()
            .map_err(crate::error::wasm)
            .map_err(crate::error::builder)?;

        for (name, part) in self.inner.fields.iter() {
            part.append_to_form(name, &form)?;
        }
        Ok(form)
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
        Part::new(body)
    }

    /// Makes a new parameter from arbitrary bytes.
    ///
    /// Browser FormData serializes byte parts as files and supplies a default
    /// filename (typically `blob`) unless you set one.
    pub fn bytes<T>(value: T) -> Part
    where
        T: Into<Cow<'static, [u8]>>,
    {
        let body = match value.into() {
            Cow::Borrowed(slice) => Body::from(slice),
            Cow::Owned(vec) => Body::from(vec),
        };
        Part::new(body)
    }

    /// Makes a new parameter from a body.
    ///
    /// Nested multipart bodies are unsupported and produce a builder error
    /// when the request is sent.
    pub fn stream<T: Into<Body>>(value: T) -> Part {
        Part::new(value.into())
    }

    fn new(value: Body) -> Part {
        Part {
            meta: PartMetadata::new(),
            value,
        }
    }

    /// Tries to set the MIME type of this part.
    ///
    /// A typed text part is encoded as a browser Blob, so it receives a
    /// default filename unless you set one. Sending returns a builder error
    /// if browser Blob normalization changes the MIME type.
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

    /// Sets the part's `Content-Type` header.
    ///
    /// Browser FormData cannot represent arbitrary per-part headers. Sending
    /// the request returns a builder error if these headers include anything
    /// other than a single valid `Content-Type`, or if it conflicts with
    /// [`mime_str`](Self::mime_str). An empty map adds no headers.
    pub fn headers(self, headers: HeaderMap) -> Part {
        self.with_inner(move |inner| inner.headers(headers))
    }

    fn with_inner<F>(self, func: F) -> Self
    where
        F: FnOnce(PartMetadata) -> PartMetadata,
    {
        Part {
            meta: func(self.meta),
            value: self.value,
        }
    }

    fn append_to_form(&self, name: &str, form: &FormData) -> crate::Result<()> {
        use super::body::Single;

        let single = self
            .value
            .as_single()
            .ok_or_else(|| crate::error::builder("nested multipart bodies are not supported"))?;
        let meta = self.metadata();
        let mut mime = meta.mime.as_ref();
        let header_mime;
        if !meta.headers.is_empty() {
            let header = meta
                .headers
                .get(CONTENT_TYPE)
                .filter(|_| meta.headers.len() == 1)
                .ok_or_else(|| {
                    crate::error::builder(
                        "browser multipart parts support only one Content-Type header",
                    )
                })?;
            header_mime = header
                .to_str()
                .map_err(crate::error::builder)?
                .parse::<Mime>()
                .map_err(crate::error::builder)?;
            if mime.is_some_and(|mime| mime != &header_mime) {
                return Err(crate::error::builder(
                    "multipart Content-Type header conflicts with the part's MIME type",
                ));
            }
            mime = Some(&header_mime);
        }

        // Only a Blob can carry a filename or an explicit MIME type. Keep
        // bare text as a regular form field rather than promoting it to a file.
        if let Single::Text(text) = single {
            if mime.is_none() && meta.file_name.is_none() {
                return form
                    .append_with_str(name, text)
                    .map_err(crate::error::wasm)
                    .map_err(crate::error::builder);
            }
        }
        let blob = Self::blob(single, mime)?;

        if let Some(file_name) = &meta.file_name {
            form.append_with_blob_and_filename(name, &blob, file_name)
        } else {
            form.append_with_blob(name, &blob)
        }
        .map_err(crate::error::wasm)
        .map_err(crate::error::builder)
    }

    fn blob(single: &super::body::Single, mime: Option<&Mime>) -> crate::Result<web_sys::Blob> {
        use web_sys::{Blob, BlobPropertyBag};

        let properties = BlobPropertyBag::new();
        if let Some(mime) = mime {
            properties.set_type(mime.as_ref());
        }

        let body_array = js_sys::Array::new();
        body_array.push(&single.to_js_value());

        let blob = Blob::new_with_u8_array_sequence_and_options(body_array.as_ref(), &properties)
            .map_err(crate::error::wasm)
            .map_err(crate::error::builder)?;

        // Blob normalizes its entire type string to lowercase. This can
        // change a case-sensitive MIME parameter, not just its spelling.
        if let Some(mime) = mime {
            if blob.type_().parse::<Mime>().ok().as_ref() != Some(mime) {
                return Err(crate::error::builder(
                    "browser Blob cannot represent the requested multipart MIME type",
                ));
            }
        }
        Ok(blob)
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
    fn metadata(&self) -> &PartMetadata {
        &self.meta
    }
}

// ===== impl FormParts =====

impl<P: PartProps> FormParts<P> {
    pub(crate) fn new() -> Self {
        FormParts { fields: Vec::new() }
    }

    /// Adds a customized Part.
    pub(crate) fn part<T>(mut self, name: T, part: P) -> Self
    where
        T: Into<Cow<'static, str>>,
    {
        self.fields.push((name.into(), part));
        self
    }
}

impl<P: fmt::Debug> FormParts<P> {
    pub(crate) fn fmt_fields(&self, ty_name: &'static str, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct(ty_name)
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



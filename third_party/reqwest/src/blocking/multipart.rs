//! multipart/form-data
//!
//! To send a `multipart/form-data` body, a [`Form`] is built up, adding
//! fields or customized [`Part`]s, and then calling the
//! [`multipart`][builder] method on the `RequestBuilder`.
//!
//! # Example
//!
//! ```
//! use reqwest::blocking::multipart;
//!
//! # fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let form = multipart::Form::new()
//!     // Adding just a simple text field...
//!     .text("username", "seanmonstar")
//!     // And a file...
//!     .file("photo", "/path/to/photo.png")?;
//!
//! // Customize all the details of a Part if needed...
//! let bio = multipart::Part::text("hallo peeps")
//!     .file_name("bio.txt")
//!     .mime_str("text/plain")?;
//!
//! // Add the custom part to our form...
//! let form = form.part("biography", bio);
//!
//! // And finally, send the form
//! let client = reqwest::blocking::Client::new();
//! let resp = client
//!     .post("http://localhost:8080/user")
//!     .multipart(form)
//!     .send()?;
//! # Ok(())
//! # }
//! # fn main() {}
//! ```
//!
//! [builder]: ../struct.RequestBuilder.html#method.multipart
use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;

use mime_guess::{self, Mime};

use super::Body;
use crate::async_impl::multipart::{FormParts, PartMetadata, PartProps, PercentEncoding};
use crate::header::HeaderMap;

/// A multipart/form-data request.
pub struct Form {
    inner: FormParts<Part>,
}

/// A field in a multipart form.
pub struct Part {
    meta: PartMetadata,
    value: Body,
}

impl Default for Form {
    fn default() -> Self {
        Self::new()
    }
}

impl Form {
    /// Creates a new Form without any content.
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
    /// let form = reqwest::blocking::multipart::Form::new()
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
    /// # fn run() -> std::io::Result<()> {
    /// let form = reqwest::blocking::multipart::Form::new()
    ///     .file("key", "/path/to/file")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Errors when the file cannot be opened.
    pub fn file<T, U>(self, name: T, path: U) -> io::Result<Form>
    where
        T: Into<Cow<'static, str>>,
        U: AsRef<Path>,
    {
        Ok(self.part(name, Part::file(path)?))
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

    pub(crate) fn reader(self) -> Reader {
        Reader::new(self)
    }

    /// Produce a reader over the multipart form data.
    ///
    /// A form with no fields yields no bytes. Add at least one part if the
    /// receiving multipart parser requires a delimited body.
    pub fn into_reader(self) -> impl Read {
        self.reader()
    }

    // If predictable, computes the length the request will have
    // The length should be predictable if only String and file fields have been added,
    // but not if a generic reader has been added;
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

    /// Adds a generic reader.
    ///
    /// Does not set filename or mime.
    pub fn reader<T: Read + Send + 'static>(value: T) -> Part {
        Part::new(Body::new(value))
    }

    /// Adds a generic reader with known length.
    ///
    /// Does not set filename or mime.
    pub fn reader_with_length<T: Read + Send + 'static>(value: T, length: u64) -> Part {
        Part::new(Body::sized(value, length))
    }

    /// Makes a file parameter.
    ///
    /// # Errors
    ///
    /// Errors when the file cannot be opened.
    pub fn file<T: AsRef<Path>>(path: T) -> io::Result<Part> {
        let path = path.as_ref();
        let file_name = path
            .file_name()
            .map(|filename| filename.to_string_lossy().into_owned());
        let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
        let mime = mime_guess::from_ext(ext).first_or_octet_stream();
        let file = File::open(path)?;
        let field = Part::new(Body::from(file)).mime(mime);

        Ok(if let Some(file_name) = file_name {
            field.file_name(file_name)
        } else {
            field
        })
    }

    fn new(value: Body) -> Part {
        Part {
            meta: PartMetadata::new(),
            value,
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
            value: self.value,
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
        self.value.len()
    }

    fn metadata(&self) -> &PartMetadata {
        &self.meta
    }
}

pub(crate) struct Reader {
    boundary: String,
    percent_encoding: PercentEncoding,
    fields: std::vec::IntoIter<(Cow<'static, str>, Part)>,
    computed_headers: std::vec::IntoIter<Vec<u8>>,
    active_reader: Option<Box<dyn Read + Send>>,
    pending_error: Option<io::Error>,
    emitted_end: bool,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Reader")
            .field("boundary", &self.boundary)
            .field("remaining_fields", &self.fields.as_slice())
            .finish()
    }
}

impl Reader {
    fn new(form: Form) -> Reader {
        let FormParts {
            boundary,
            percent_encoding,
            fields,
            computed_headers,
        } = form.inner;
        let mut reader = Reader {
            boundary,
            percent_encoding,
            fields: fields.into_iter(),
            computed_headers: computed_headers.into_iter(),
            active_reader: None,
            pending_error: None,
            emitted_end: false,
        };
        reader.next_reader();
        reader
    }

    fn next_reader(&mut self) {
        self.active_reader = if let Some((name, field)) = self.fields.next() {
            let boundary = Cursor::new(format!("--{}\r\n", self.boundary));
            let header = Cursor::new({
                let mut h = self.computed_headers.next().unwrap_or_else(|| {
                    self.percent_encoding
                        .encode_headers(&name, field.metadata())
                });
                h.extend_from_slice(b"\r\n\r\n");
                h
            });
            let reader = boundary
                .chain(header)
                .chain(field.value.into_reader())
                .chain(Cursor::new("\r\n"));
            Some(Box::new(reader))
        } else if !self.emitted_end {
            self.emitted_end = true;
            Some(Box::new(Cursor::new(format!("--{}--\r\n", self.boundary))))
        } else {
            None
        };
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(err) = self.pending_error.take() {
            return Err(err);
        }

        let mut total = 0;
        while let Some(reader) = self.active_reader.as_mut() {
            match reader.read(&mut buf[total..]) {
                Ok(0) => self.next_reader(),
                Ok(n) => {
                    total += n;
                    if total == buf.len() {
                        break;
                    }
                }
                Err(err) if total == 0 => return Err(err),
                Err(err) => {
                    // Report the bytes already copied before reporting the error.
                    self.pending_error = Some(err);
                    break;
                }
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ProgressThenError {
        calls: u8,
        kind: io::ErrorKind,
    }

    impl Read for ProgressThenError {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let call = self.calls;
            self.calls += 1;
            match call {
                0 => (&b"ab"[..]).read(buf),
                1 => Err(self.kind.into()),
                2 => (&b"cd"[..]).read(buf),
                _ => Ok(0),
            }
        }
    }

    #[test]
    fn audited_blocking_multipart_keeps_progress_before_errors() {
        for kind in [io::ErrorKind::Interrupted, io::ErrorKind::Other] {
            let form =
                Form::new().part("field", Part::reader(ProgressThenError { calls: 0, kind }));
            let expected = format!(
                "--{}\r\nContent-Disposition: form-data; name=\"field\"\r\n\r\nabcd\r\n--{}--\r\n",
                form.boundary(),
                form.boundary()
            );
            let mut reader = form.reader();
            let mut prefix = [0; 4096];
            let n = reader.read(&mut prefix).unwrap();
            assert!(prefix[..n].ends_with(b"ab"));
            assert_eq!(reader.read(&mut []).unwrap(), 0);
            if kind != io::ErrorKind::Interrupted {
                assert_eq!(reader.read(&mut prefix[n..]).unwrap_err().kind(), kind);
            }
            let mut bytes = prefix[..n].to_vec();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, expected.as_bytes());
        }
    }

    #[test]
    fn audited_blocking_multipart_preserves_order_and_cached_headers() {
        for cache in [false, true] {
            let mut form = Form::new();
            let mut expected = String::new();
            for index in 0..128 {
                expected.push_str(&format!(
                    "--{}\r\nContent-Disposition: form-data; name=\"field{index}\"\r\n\r\n{index}\r\n",
                    form.boundary()
                ));
                form = form.text(format!("field{index}"), index.to_string());
            }
            expected.push_str(&format!("--{}--\r\n", form.boundary()));
            if cache {
                assert_eq!(form.compute_length(), Some(expected.len() as u64));
            }
            let mut encoded = Vec::new();
            form.into_reader().read_to_end(&mut encoded).unwrap();
            assert_eq!(encoded, expected.as_bytes());
        }
        let mut empty = Form::new();
        let expected = format!("--{}--\r\n", empty.boundary());
        assert_eq!(empty.compute_length(), Some(expected.len() as u64));
        let mut encoded = Vec::new();
        empty.into_reader().read_to_end(&mut encoded).unwrap();
        assert_eq!(encoded, expected.as_bytes());
    }

    #[test]
    fn audited_blocking_multipart_checks_individual_sized_parts() {
        let form = Form::new()
            .part("bounded", Part::reader_with_length(&b"abcd"[..], 2))
            .text("next", "value");
        let mut encoded = Vec::new();
        form.into_reader().read_to_end(&mut encoded).unwrap();
        let encoded = String::from_utf8(encoded).unwrap();
        assert!(encoded.contains("\r\n\r\nab\r\n"));
        assert!(encoded.contains("\r\n\r\nvalue\r\n"));
        assert!(!encoded.contains("abcd"));

        let form = Form::new().part("short", Part::reader_with_length(&b"ab"[..], 3));
        assert_eq!(
            form.into_reader()
                .read_to_end(&mut Vec::new())
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

use bytes::Bytes;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::time::Duration;

const INITIAL_JSON_BYTES: usize = 2048;

/// A JSON request body serialized once into reference-counted bytes.
///
/// Clones share the encoded allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedJsonBody {
    bytes: Bytes,
}

impl EncodedJsonBody {
    /// Serializes `value` into a reusable JSON body.
    pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self, serde_json::Error> {
        serde_json::to_vec(value).map(|bytes| Self {
            bytes: Bytes::from(bytes),
        })
    }

    /// Encode once, stopping at the first write beyond the output limit.
    /// This bounds the buffered bytes, not the scan of a long unescaped string
    /// the serializer may perform before a write.
    pub fn encode_bounded<T: Serialize + ?Sized>(
        value: &T,
        limit: usize,
    ) -> Result<Self, serde_json::Error> {
        struct BoundedWriter {
            bytes: Vec<u8>,
            limit: usize,
        }

        impl Write for BoundedWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.write_all(bytes)?;
                Ok(bytes.len())
            }

            fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
                let remaining = self.limit - self.bytes.len();
                if bytes.len() > remaining {
                    return Err(io::ErrorKind::Other.into());
                }
                // Don't let geometric growth reserve more than the lane budget.
                let capacity = self.bytes.capacity();
                if capacity > self.limit / 2 && self.bytes.len() + bytes.len() > capacity {
                    self.bytes.reserve_exact(remaining);
                }
                self.bytes.extend_from_slice(bytes);
                Ok(())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = BoundedWriter {
            bytes: Vec::with_capacity(limit.min(INITIAL_JSON_BYTES)),
            limit,
        };
        serde_json::to_writer(&mut writer, value)?;
        Ok(Self {
            bytes: Bytes::from(writer.bytes),
        })
    }

    /// Hash the exact encoded bytes after a bounded request is known to fit.
    pub fn sha256(&self) -> String {
        hex::encode(Sha256::digest(&self.bytes))
    }

    /// Optionally preserve an identity of the exact JSON bytes without a second
    /// payload walk at the dispatch callback. Hash in blocks rather than for
    /// every small fragment emitted by the serializer.
    pub fn encode_with_sha256<T: Serialize + ?Sized>(
        value: &T,
    ) -> Result<(Self, String), serde_json::Error> {
        #[derive(Default)]
        struct DigestWriter {
            bytes: Vec<u8>,
            hasher: Sha256,
            hashed: usize,
        }

        impl Write for DigestWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.write_all(bytes)?;
                Ok(bytes.len())
            }

            fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
                self.bytes.extend_from_slice(bytes);
                if self.bytes.len() - self.hashed >= 16 * 1024 {
                    self.hasher.update(&self.bytes[self.hashed..]);
                    self.hashed = self.bytes.len();
                }
                Ok(())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = DigestWriter {
            bytes: Vec::with_capacity(INITIAL_JSON_BYTES),
            ..Default::default()
        };
        serde_json::to_writer(&mut writer, value)?;
        writer.hasher.update(&writer.bytes[writer.hashed..]);
        let hash = hex::encode(writer.hasher.finalize());
        Ok((Self {
            bytes: Bytes::from(writer.bytes),
        }, hash))
    }

    /// Returns a reference-counted view of the encoded JSON without copying it.
    pub fn shared_bytes(&self) -> Bytes {
        self.bytes.clone()
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Option<EncodedJsonBody>,
    pub timeout: Option<Duration>,
    /// Receive bound for unary success bodies; never applies to streaming output.
    pub max_response_bytes: Option<usize>,
}

impl Request {
    pub fn new(method: Method, url: String) -> Self {
        Self {
            method,
            url,
            headers: HeaderMap::new(),
            body: None,
            timeout: None,
            max_response_bytes: None,
        }
    }

    /// Attaches the exact bytes that will be sent. A content type that the headers
    /// already name stays.
    pub fn set_json_body(&mut self, body: EncodedJsonBody) {
        if !self.headers.contains_key(http::header::CONTENT_TYPE) {
            self.headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
        }
        self.body = Some(body);
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: http::StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

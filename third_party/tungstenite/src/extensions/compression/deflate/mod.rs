// KD4: production-only vendor; upstream revision in Cargo.toml. Handshake logging redacted.
//! Implements "permessage-deflate" PMCE defined in [RFC 7692 Section 7]
//!
//! [RFC 7692 Section 7]: https://tools.ietf.org/html/rfc7692#section-7
use bytes::Bytes;
use flate2::{Compress, Decompress, FlushCompress, FlushDecompress, Status};
use std::{collections::VecDeque, io};
use thiserror::Error;

use crate::{
    extensions::compression::DecompressionError,
    protocol::{frame::Fragment, Role},
};

mod config;
#[cfg_attr(not(feature = "handshake"), allow(unused_imports))]
pub(crate) use config::ParameterError as DeflateParameterError;
pub use config::{
    DeflateConfig, NegotiationError as DeflateNegotiationError, PermessageDeflateConfig,
    PER_MESSAGE_DEFLATE as EXTENSION_NAME,
};

#[derive(Debug)]
/// Manages per message compression using DEFLATE.
pub struct DeflateContext {
    compress: DeflateCompress,
    decompress: DeflateDecompress,
}

/// Errors from `permessage-deflate` extension.
#[derive(Copy, Clone, Debug, Error, PartialEq, Eq)]
pub enum DeflateError {
    /// Compress failed
    #[error("Failed to compress")]
    Compress,
    /// Decompress failed
    #[error("Failed to decompress")]
    Decompress,
}

#[derive(Debug)]
struct DeflateCompress {
    own_context_takeover: bool,
    /// The actual compressor to run payloads through.
    ///
    /// Use the low-level [`Compress`] API instead of the higher-level
    /// [`flate2::zlib::write::ZlibEncoder`] so we can compress directly into
    /// the output buffer instead of the intermediate one that that type holds.
    compressor: Compress,
}

struct DeflateDecompress {
    /// The actual decompressor to run payloads through.
    ///
    /// Use the low-level [`Decompress`] API instead of the higher-level
    /// [`flate2::zlib::write::ZlibDecoder`] so we can decompress directly into
    /// the output buffer instead of the intermediate one that that type holds.
    /// This also lets us avoid some decompression errors that the higher-level
    /// version exhibited with certain highly-compressed payloads.
    decompressor: Decompress,
    peer_context_takeover: bool,
    window_len: usize,
    history: VecDeque<u8>,
    failed: bool,
}

impl std::fmt::Debug for DeflateDecompress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeflateDecompress")
            .field("peer_context_takeover", &self.peer_context_takeover)
            .field("window_len", &self.window_len)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl DeflateContext {
    pub(crate) fn new(role: Role, config: DeflateConfig) -> Self {
        let DeflateConfig {
            server_no_context_takeover,
            client_no_context_takeover,
            compression,
            ..
        } = config;

        // Per RFC 7692 Section 7:
        //
        //      These parameters enable two methods (no_context_takeover and
        //      max_window_bits) of constraining memory usage that may be
        //      applied independently to either direction of WebSocket traffic.
        //      The extension parameters with the "client_" prefix are used by
        //      the client to configure its compressor and by the server to
        //      configure its decompressor.  The extension parameters with the
        //      "server_" prefix are used by the server to configure its
        //      compressor and by the client to configure its decompressor.  All
        //      four parameters are defined for both a client's extension
        //      negotiation offer and a server's extension negotiation response.
        //
        // Here `role` is for our own end of the connection, as opposed to the
        // peer end.
        let (own_no_context_takeover, peer_no_context_takeover) = match role {
            Role::Client => (client_no_context_takeover, server_no_context_takeover),
            Role::Server => (server_no_context_takeover, client_no_context_takeover),
        };

        // Both ends of the connection act as both compressor and decompressor.
        // We compress with the window size for our role and decompress with the
        // size for the opposite role.
        let (compressor_window_bits, decompressor_window_bits) = match role {
            Role::Client => (config.client_max_window_bits(), config.server_max_window_bits()),
            Role::Server => (config.server_max_window_bits(), config.client_max_window_bits()),
        };

        DeflateContext {
            compress: DeflateCompress {
                own_context_takeover: !own_no_context_takeover,
                compressor: Compress::new_with_window_bits(
                    compression,
                    false,
                    compressor_window_bits.get(),
                ),
            },
            decompress: DeflateDecompress {
                peer_context_takeover: !peer_no_context_takeover,
                window_len: 1usize << decompressor_window_bits.get(),
                history: VecDeque::new(),
                failed: false,
                decompressor: Decompress::new_with_window_bits(
                    false,
                    decompressor_window_bits.get(),
                ),
            },
        }
    }

    /// Compress one fragment, finishing the message on [`Fragment::Final`].
    pub(crate) fn compress(
        &mut self,
        data: &[u8],
        fragment: Fragment,
    ) -> Result<Bytes, DeflateError> {
        self.compress.compress(data, fragment).map_err(|e| {
            self.reset_compressor();
            log::debug!("compression failed: {e}");
            DeflateError::Compress
        })
    }

    /// Compress one piece of a message that is sent as a single frame, appending
    /// to `output`. Only [`Fragment::Final`] flushes, so the pieces form the same
    /// kind of payload as one [`Self::compress`] call over the whole message.
    pub(crate) fn compress_part(
        &mut self,
        data: &[u8],
        fragment: Fragment,
        output: &mut Vec<u8>,
    ) -> Result<(), DeflateError> {
        self.compress.compress_part(data, fragment, output).map_err(|e| {
            self.reset_compressor();
            log::debug!("compression failed: {e}");
            DeflateError::Compress
        })
    }

    pub(crate) fn reset_compressor(&mut self) {
        self.compress.compressor.reset();
    }

    /// Decompress the payload in a received frame.
    ///
    /// The `is_final` argument should only be set when calling with the contents of the last frame in a message.
    pub(crate) fn decompress(
        &mut self,
        data: &[u8],
        is_final: bool,
        size_limit: usize,
    ) -> Result<Bytes, DecompressionError<DeflateError>> {
        self.decompress.decompress(data, is_final, size_limit).map_err(|e| {
            e.map(|e: std::io::Error| {
                log::debug!("decompression failed: {e}");
                DeflateError::Decompress
            })
        })
    }
}

const ELIDED_TRAILER_BLOCK_CONTENTS: &[u8] = &[0x00, 0x00, 0xff, 0xff];

impl DeflateCompress {
    /// Flush each fragment so the peer can decompress it as it arrives.
    fn compress(&mut self, mut data: &[u8], fragment: Fragment) -> Result<Bytes, std::io::Error> {
        log::trace!("compressing message payload with {} bytes", data.len());
        if data.is_empty() {
            // Fast path for an empty payload: it gets DEFLATE compressed to a
            // zero-length uncompressed block, which conveniently is
            // concat([0x00], ELIDED_TRAILER_BLOCK_CONTENTS). Then, per the RFC,
            // we elide the trailing 4 bytes to get a single 0x00 byte as the
            // compressed payload.
            if fragment == Fragment::More {
                return Ok(Bytes::new());
            }
            if !self.own_context_takeover {
                self.compressor.reset();
            }
            return Ok(Bytes::from_static(&[0x00]));
        }

        let mut output = Vec::new();
        // Separate scratch from the result so a no-progress completion probe doesn't
        // force growth of the result, and small outputs don't inherit a large allocation.
        let mut scratch = [0; 4096];
        while !data.is_empty() {
            let (before_in, before_out) = (self.compressor.total_in(), self.compressor.total_out());
            self.compressor.compress(data, &mut scratch, FlushCompress::None)?;
            let read = (self.compressor.total_in() - before_in) as usize;
            let written = (self.compressor.total_out() - before_out) as usize;
            if read == 0 && written == 0 {
                return Err(io::Error::other("deflate made no progress with pending input"));
            }
            output.extend_from_slice(&scratch[..written]);
            data = &data[read..];
        }

        loop {
            let before_out = self.compressor.total_out();
            self.compressor.compress(&[], &mut scratch, FlushCompress::Sync)?;
            let written = (self.compressor.total_out() - before_out) as usize;
            if written == 0 {
                break;
            }
            output.extend_from_slice(&scratch[..written]);
        }

        if !output.ends_with(ELIDED_TRAILER_BLOCK_CONTENTS) {
            return Err(io::Error::other("deflate did not complete its sync flush"));
        }
        if fragment == Fragment::Final {
            output.truncate(output.len() - ELIDED_TRAILER_BLOCK_CONTENTS.len());
            if !self.own_context_takeover {
                self.compressor.reset();
            }
        }

        log::trace!("finished compression into {} bytes", output.len());
        Ok(Bytes::from(output))
    }

    /// Feed `data` without flushing. On [`Fragment::Final`], end the message as
    /// [`Self::compress`] does. `output` holds everything the message produced so far.
    fn compress_part(
        &mut self,
        mut data: &[u8],
        fragment: Fragment,
        output: &mut Vec<u8>,
    ) -> Result<(), std::io::Error> {
        let mut scratch = [0; 4096];
        while !data.is_empty() {
            let (before_in, before_out) = (self.compressor.total_in(), self.compressor.total_out());
            self.compressor.compress(data, &mut scratch, FlushCompress::None)?;
            let read = (self.compressor.total_in() - before_in) as usize;
            let written = (self.compressor.total_out() - before_out) as usize;
            if read == 0 && written == 0 {
                return Err(io::Error::other("deflate made no progress with pending input"));
            }
            output.extend_from_slice(&scratch[..written]);
            data = &data[read..];
        }
        if fragment == Fragment::More {
            return Ok(());
        }

        loop {
            let before_out = self.compressor.total_out();
            self.compressor.compress(&[], &mut scratch, FlushCompress::Sync)?;
            let written = (self.compressor.total_out() - before_out) as usize;
            if written == 0 {
                break;
            }
            output.extend_from_slice(&scratch[..written]);
        }

        if output.is_empty() {
            // No piece carried data, so there was nothing to flush: the message
            // is the empty one that `compress` encodes without the compressor.
            output.push(0x00);
        } else if output.ends_with(ELIDED_TRAILER_BLOCK_CONTENTS) {
            output.truncate(output.len() - ELIDED_TRAILER_BLOCK_CONTENTS.len());
        } else {
            return Err(io::Error::other("deflate did not complete its sync flush"));
        }
        if !self.own_context_takeover {
            self.compressor.reset();
        }
        Ok(())
    }
}

impl DeflateDecompress {
    /// Decompress one fragment, never asking the inflater to produce more than the
    /// remaining message budget plus a single byte to detect overflow.
    fn decompress(
        &mut self,
        data: &[u8],
        is_final: bool,
        size_limit: usize,
    ) -> Result<Bytes, DecompressionError<io::Error>> {
        if self.failed {
            return Err(io::Error::other("inflater cannot continue after a failed message").into());
        }

        let mut output = Vec::new();
        let result = (|| {
            self.inflate(data, false, size_limit, &mut output)?;
            if is_final {
                // A final payload ends after the stored-block header, not in any
                // other bitstream state. In the KD4 zlib-rs backend this checks
                // the decoder position rather than trusting trailer consumption.
                if self.decompressor.at_sync_point() == Some(false) {
                    return Err(io::Error::other("invalid permessage-deflate message boundary").into());
                }
                // The synthetic LEN/NLEN bytes of the empty stored block must
                // be consumed without producing application data.
                self.inflate(ELIDED_TRAILER_BLOCK_CONTENTS, true, size_limit, &mut output)?;
                if !self.peer_context_takeover {
                    self.decompressor.reset(false);
                    self.history.clear();
                }
            }
            Ok(())
        })();
        if result.is_err() {
            self.failed = true;
        }
        result.map(|()| Bytes::from(output))
    }

    fn inflate(
        &mut self,
        mut input: &[u8],
        trailer: bool,
        size_limit: usize,
        output: &mut Vec<u8>,
    ) -> Result<(), DecompressionError<io::Error>> {
        let mut scratch = [0; 8192];
        loop {
            let remaining = size_limit - output.len();
            let available = scratch.len().min(remaining.saturating_add(1));
            let (before_in, before_out) =
                (self.decompressor.total_in(), self.decompressor.total_out());
            let status = self.decompressor.decompress(
                input,
                &mut scratch[..available],
                FlushDecompress::None,
            )?;
            let read = (self.decompressor.total_in() - before_in) as usize;
            let written = (self.decompressor.total_out() - before_out) as usize;
            input = &input[read..];

            if trailer && (written != 0 || status == Status::StreamEnd) {
                return Err(io::Error::other("invalid permessage-deflate message boundary").into());
            }
            if written > remaining {
                return Err(DecompressionError::SizeLimitReached);
            }
            if written != 0 {
                let needed = output.len() + written;
                if needed > output.capacity() {
                    let capacity = output.capacity().saturating_mul(2).max(needed).min(size_limit);
                    output.try_reserve_exact(capacity - output.len()).map_err(io::Error::other)?;
                }
                let written = &scratch[..written];
                self.remember(written);
                output.extend_from_slice(written);
            }

            if status == Status::StreamEnd {
                // RFC 7692 permits BFINAL blocks. Start the next byte-aligned
                // deflate stream with exactly the history the peer can reference.
                self.decompressor.reset(false);
                if !self.history.is_empty() {
                    self.decompressor.set_dictionary(self.history.make_contiguous())?;
                }
            } else if read == 0 && written == 0 {
                if !input.is_empty() {
                    return Err(
                        io::Error::other("inflate made no progress with pending input").into()
                    );
                }
                break;
            }

            // An exactly full output slice can hide pending inflater output, even
            // after the input ran out. Probe with the newly computed output budget.
            if input.is_empty() && written < available {
                break;
            }
        }
        Ok(())
    }

    fn remember(&mut self, data: &[u8]) {
        if data.len() >= self.window_len {
            self.history.clear();
            self.history.extend(&data[data.len() - self.window_len..]);
        } else {
            let discard = (self.history.len() + data.len()).saturating_sub(self.window_len);
            drop(self.history.drain(..discard));
            self.history.extend(data);
        }
    }
}

impl From<DeflateContext> for super::PerMessageCompressionContext {
    fn from(value: DeflateContext) -> Self {
        Self::Deflate(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_fragments_can_fill_the_budget_exactly() {
        let mut client = DeflateContext::new(Role::Client, DeflateConfig::new());
        let mut server = DeflateContext::new(Role::Server, DeflateConfig::new());
        let first = b"hello ".repeat(2048);
        let last = b"world".repeat(1024);
        let wire_first = client.compress.compress(&first, Fragment::More).unwrap();
        let wire_last = client.compress.compress(&last, Fragment::Final).unwrap();
        let mut decoded = server
            .decompress(&wire_first, false, first.len() + last.len())
            .unwrap()
            .to_vec();
        let remaining = first.len() + last.len() - decoded.len();
        decoded.extend_from_slice(&server.decompress(&wire_last, true, remaining).unwrap());
        assert_eq!(decoded, [first, last].concat());

        let wire_empty = client.compress.compress(b"", Fragment::Final).unwrap();
        assert!(server.decompress(&wire_empty, true, 0).unwrap().is_empty());
    }
}

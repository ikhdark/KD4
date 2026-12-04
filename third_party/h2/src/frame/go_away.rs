use std::fmt;

use bytes::{BufMut, Bytes};

use crate::frame::{self, Error, Head, Kind, Reason, StreamId};

#[derive(Clone, Eq, PartialEq)]
pub struct GoAway {
    last_stream_id: StreamId,
    error_code: Reason,
    debug_data: Bytes,
}

impl GoAway {
    pub fn new(last_stream_id: StreamId, reason: Reason) -> Self {
        GoAway {
            last_stream_id,
            error_code: reason,
            debug_data: Bytes::new(),
        }
    }

    pub fn with_debug_data(last_stream_id: StreamId, reason: Reason, debug_data: Bytes) -> Self {
        Self {
            last_stream_id,
            error_code: reason,
            debug_data,
        }
    }

    pub fn last_stream_id(&self) -> StreamId {
        self.last_stream_id
    }

    pub fn reason(&self) -> Reason {
        self.error_code
    }

    pub fn debug_data(&self) -> &Bytes {
        &self.debug_data
    }

    pub fn load(head: Head, payload: &[u8]) -> Result<GoAway, Error> {
        debug_assert_eq!(head.kind(), crate::frame::Kind::GoAway);

        // The GOAWAY frame applies to the connection, not a specific stream.
        // An endpoint MUST treat a GOAWAY frame with a stream identifier
        // other than 0x00 as a connection error (Section 5.4.1) of type
        // PROTOCOL_ERROR.
        if !head.stream_id().is_zero() {
            return Err(Error::InvalidStreamId);
        }

        if payload.len() < 8 {
            return Err(Error::BadFrameSize);
        }

        let (last_stream_id, _) = StreamId::parse(&payload[..4]);
        let error_code = unpack_octets_4!(payload, 4, u32);
        let debug_data = Bytes::copy_from_slice(&payload[8..]);

        Ok(GoAway {
            last_stream_id,
            error_code: error_code.into(),
            debug_data,
        })
    }

    /// Encodes the complete debug payload. Panics if the frame exceeds the wire length limit.
    #[cfg(any(test, feature = "unstable"))]
    pub fn encode<B: BufMut>(&self, dst: &mut B) {
        self.encode_with_debug_len(self.debug_data.len(), dst);
    }

    pub(crate) fn encode_with_max<B: BufMut>(&self, max_frame_size: usize, dst: &mut B) {
        debug_assert!(max_frame_size >= 8);
        // The debug suffix is optional and a GOAWAY cannot be fragmented.
        self.encode_with_debug_len(self.debug_data.len().min(max_frame_size - 8), dst);
    }

    fn encode_with_debug_len<B: BufMut>(&self, debug_len: usize, dst: &mut B) {
        tracing::trace!("encoding GO_AWAY; code={:?}", self.error_code);
        let head = Head::new(Kind::GoAway, 0, StreamId::zero());
        head.encode(8 + debug_len, dst);
        dst.put_u32(self.last_stream_id.into());
        dst.put_u32(self.error_code.into());
        dst.put_slice(&self.debug_data[..debug_len]);
    }
}

impl<B> From<GoAway> for frame::Frame<B> {
    fn from(src: GoAway) -> Self {
        frame::Frame::GoAway(src)
    }
}

impl fmt::Debug for GoAway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("GoAway");
        builder.field("error_code", &self.error_code);
        builder.field("last_stream_id", &self.last_stream_id);

        if !self.debug_data.is_empty() {
            builder.field("debug_data", &self.debug_data);
        }

        builder.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_limits_optional_debug_data_but_not_the_goaway_fields() {
        let frame = GoAway::with_debug_data(
            StreamId::from(1),
            Reason::NO_ERROR,
            Bytes::from_static(b"details"),
        );
        let mut out = bytes::BytesMut::new();
        frame.encode_with_max(10, &mut out);
        let loaded = GoAway::load(Head::parse(&out), &out[frame::HEADER_LEN..]).unwrap();
        assert_eq!(loaded.last_stream_id(), frame.last_stream_id());
        assert_eq!(loaded.reason(), frame.reason());
        assert_eq!(loaded.debug_data().as_ref(), b"de");

        out.clear();
        frame.encode(&mut out);
        let loaded = GoAway::load(Head::parse(&out), &out[frame::HEADER_LEN..]).unwrap();
        assert_eq!(loaded, frame);
    }
}

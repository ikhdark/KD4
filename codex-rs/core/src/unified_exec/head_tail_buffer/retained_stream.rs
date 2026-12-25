//! Owns reading retained stream bytes by producer position.

use std::borrow::Cow;

use super::INCOMPLETE_CAPTURE_MARKER;
use super::display_bytes;
use super::omitted_output_marker;

/// Producer coordinates of a stream snapshot taken with
/// `to_bytes_with_loss_notice(&[])`, so a retired process rescans it exactly.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StreamLayout {
    pub(super) capture_incomplete: bool,
    pub(super) head: usize,
    pub(super) omitted: usize,
    pub(super) lag_seams: Vec<usize>,
    pub(super) lag_overflow: Option<(usize, usize)>,
}

impl StreamLayout {
    pub(in crate::unified_exec) fn display_bytes<'a>(&self, snapshot: &'a [u8]) -> Cow<'a, [u8]> {
        display_bytes(
            snapshot,
            self.head,
            self.omitted,
            &self.lag_seams,
            self.lag_overflow,
        )
    }
}

/// Retained bytes of a cumulative stream in producer coordinates.
pub(in crate::unified_exec) struct RetainedStream<'a> {
    pub(super) capture_incomplete: bool,
    pub(super) head: &'a [u8],
    pub(super) tail: [&'a [u8]; 2],
    pub(super) omitted: usize,
    pub(super) lag_seams: &'a [usize],
    pub(super) lag_overflow: Option<(usize, usize)>,
}

impl<'a> RetainedStream<'a> {
    pub(in crate::unified_exec) fn frozen(snapshot: &'a [u8], layout: &'a StreamLayout) -> Self {
        let snapshot = if layout.capture_incomplete {
            &snapshot[..snapshot.len().saturating_sub(INCOMPLETE_CAPTURE_MARKER.len())]
        } else {
            snapshot
        };
        let marker = if layout.omitted > 0 {
            omitted_output_marker(layout.omitted).len()
        } else {
            0
        };
        let head = layout.head.min(snapshot.len());
        RetainedStream {
            capture_incomplete: layout.capture_incomplete,
            head: &snapshot[..head],
            tail: [snapshot.get(head.saturating_add(marker)..).unwrap_or_default(), &[]],
            omitted: layout.omitted,
            lag_seams: &layout.lag_seams,
            lag_overflow: layout.lag_overflow,
        }
    }

    pub(super) fn tail_start(&self) -> usize {
        self.head.len().saturating_add(self.omitted)
    }

    pub(in crate::unified_exec) fn total(&self) -> usize {
        self.tail_start()
            .saturating_add(self.tail[0].len())
            .saturating_add(self.tail[1].len())
    }

    /// Whether a scan from producer position `after` examines lost bytes: an
    /// omission ending after it, or a lag seam at or after it. A seam belongs
    /// to the scan that examines the byte following it, so a cursor chain
    /// reports it once; at the end of closed output it stays visible, as exit
    /// does. Overflowed seams are reported conservatively.
    pub(in crate::unified_exec) fn lost_since(&self, after: usize, closed: bool) -> bool {
        let total = self.total();
        let examined = |seam: usize| seam < total || closed;
        self.capture_incomplete || (self.omitted > 0 && self.tail_start() > after)
            || self
                .lag_seams
                .get(self.lag_seams.partition_point(|&seam| seam < after))
                .is_some_and(|&seam| examined(seam))
            || self
                .lag_overflow
                .is_some_and(|(first, last)| last >= after && examined(first.max(after)))
    }

    /// Visit retained producer bytes from position `from` in contiguous pieces.
    /// A piece is not `joined` to the bytes before it across an omission or a
    /// lag seam; bytes between overflowed seams are skipped. The caller owns
    /// its cursor; this never acknowledges normal polling output. Returns the
    /// producer position after the last byte.
    pub(in crate::unified_exec) fn visit_since(&self, from: usize, mut visit: impl FnMut(usize, &[u8], bool)) -> usize {
        let tail_start = self.tail_start();
        let unknown = self.lag_overflow.map_or(0..0, |(first, last)| first..last);
        let mut seams = self.lag_seams[self.lag_seams.partition_point(|&seam| seam < from)..]
            .iter()
            .copied()
            .chain(self.lag_overflow.map(|(first, _)| first))
            .peekable();
        let mut position = from;
        let mut joined = true;
        for (start, bytes) in [
            (0, self.head),
            (tail_start, self.tail[0]),
            (tail_start.saturating_add(self.tail[0].len()), self.tail[1]),
        ] {
            let end = start.saturating_add(bytes.len());
            if end <= position {
                continue;
            }
            if start > position {
                position = start;
                joined = false;
            }
            while position < end {
                if unknown.contains(&position) {
                    position = unknown.end;
                    joined = false;
                    continue;
                }
                while let Some(seam) = seams.next_if(|&seam| seam <= position) {
                    joined &= seam != position;
                }
                let stop = seams.peek().map_or(end, |&seam| seam.min(end));
                visit(position, &bytes[position - start..stop - start], joined);
                position = stop;
                joined = true;
            }
        }
        self.total()
    }
}

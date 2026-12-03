use crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
use std::borrow::Cow;
use std::collections::VecDeque;

/// Absolute byte coordinates in the process-owned cumulative output artifact.
/// Notices inserted for display are not counted as producer bytes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutputChunkRanges {
    pub(crate) range: std::ops::Range<u64>,
    pub(crate) gap: Option<std::ops::Range<u64>>,
}

pub(super) fn omitted_output_marker(omitted_bytes: usize) -> Vec<u8> {
    format!(
        "\n[output truncated: {omitted_bytes} byte(s) omitted from the middle by the output retention limit]\n"
    )
    .into_bytes()
}

pub(crate) fn split_valid_utf8_prefix_with_max<'a>(
    buffer: &mut &'a [u8],
    max_bytes: usize,
    flush_incomplete: bool,
) -> Option<&'a [u8]> {
    if buffer.is_empty() || max_bytes == 0 {
        return None;
    }

    let max_len = buffer.len().min(max_bytes);
    // Retain raw bytes, including invalid sequences. The only bytes to carry
    // to another event are an incomplete scalar at this chunk boundary.
    let split = if flush_incomplete && max_len == buffer.len() {
        max_len
    } else {
        let mut remainder = &buffer[..max_len];
        loop {
            match std::str::from_utf8(remainder) {
                Ok(_) => break max_len,
                Err(error) => match error.error_len() {
                    Some(invalid) => remainder = &remainder[error.valid_up_to() + invalid..],
                    None => break max_len - remainder.len() + error.valid_up_to(),
                },
            }
        }
    };
    if split == 0 {
        return None;
    }

    let (prefix, remaining) = buffer.split_at(split);
    *buffer = remaining;
    Some(prefix)
}

/// A capped buffer that preserves a stable prefix ("head") and suffix ("tail"),
/// dropping the middle once it exceeds the configured maximum. The buffer is
/// symmetric meaning 50% of the capacity is allocated to the head and 50% is
/// allocated to the tail.
#[derive(Debug)]
pub(crate) struct HeadTailBuffer {
    pending_report: Option<Box<HeadTailBuffer>>,
    /// At most three incomplete UTF-8 bytes, carried between acknowledged
    /// observations. Raw producer artifacts are independent of this projection.
    utf8_tail: Vec<u8>,
    start_offset: Option<u64>,
    // Independent producer coordinates, carried with the pending report. They
    // count bytes, never text equality; cumulative stream buffers are untouched.
    stream_ranges: Option<[std::ops::Range<u64>; 2]>,
    max_bytes: usize,
    head_budget: usize,
    tail_budget: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_bytes: usize,
    unreported_omitted_bytes: usize,
    lagged_chunks: u64,
    unreported_lagged_chunks: u64,
    capture_incomplete: bool,
    unreported_capture_incomplete: bool,
    /// Ascending producer positions (retained plus omitted bytes) of output-loss
    /// seams, excluding seams inside the omitted middle. Once full, later
    /// seams share `lag_overflow`, whose inner positions are unknown.
    lag_seams: Vec<usize>,
    lag_overflow: Option<(usize, usize)>,
}

const MAX_LAG_SEAMS: usize = 1024;
const INCOMPLETE_CAPTURE_MARKER: &[u8] = b"\n[output capture incomplete: producer EOF unconfirmed; missing bytes unknown]\n";

impl Default for HeadTailBuffer {
    fn default() -> Self {
        Self::new(UNIFIED_EXEC_OUTPUT_MAX_BYTES)
    }
}

impl HeadTailBuffer {
    /// Create a new buffer that retains at most `max_bytes` of output.
    ///
    /// The retained output is split across a prefix ("head") and suffix ("tail")
    /// budget, dropping bytes from the middle once the limit is exceeded.
    pub(crate) fn new(max_bytes: usize) -> Self {
        let head_budget = max_bytes / 2;
        let tail_budget = max_bytes.saturating_sub(head_budget);
        Self {
            pending_report: None,
            utf8_tail: Vec::new(),
            start_offset: Some(0),
            stream_ranges: None,
            max_bytes,
            head_budget,
            tail_budget,
            head: Vec::new(),
            tail: VecDeque::new(),
            omitted_bytes: 0,
            unreported_omitted_bytes: 0,
            lagged_chunks: 0,
            unreported_lagged_chunks: 0,
            capture_incomplete: false,
            unreported_capture_incomplete: false,
            lag_seams: Vec::new(),
            lag_overflow: None,
        }
    }

    #[allow(dead_code)]
    /// Total bytes currently retained by the buffer (head + tail).
    pub(crate) fn retained_bytes(&self) -> usize {
        self.head.len().saturating_add(self.tail.len())
    }

    #[allow(dead_code)]
    /// Total bytes that were dropped from the middle due to the size cap.
    pub(crate) fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }

    /// Consume capacity-omitted bytes not yet reported by an interim response.
    ///
    /// The cumulative `omitted_bytes` value remains available for final output.
    pub(crate) fn take_unreported_omitted_bytes(&mut self) -> usize {
        std::mem::take(&mut self.unreported_omitted_bytes)
    }

    pub(crate) fn record_lagged_chunks(&mut self, skipped: u64) {
        if skipped > 0 {
            self.record_output_seam();
        }
        self.add_lagged_count(skipped);
    }

    /// A discontinuity has no byte width in retained coordinates.
    pub(crate) fn record_output_seam(&mut self) {
        self.stream_ranges = None;
        self.start_offset = None;
        self.add_loss_seam(self.retained_bytes().saturating_add(self.unreported_omitted_bytes));
    }

    fn add_loss_seam(&mut self, at: usize) {
        // The omission marker already separates decoder state across the middle.
        let (head, tail_start) = (self.head.len(), self.tail_start());
        if at >= head && at < tail_start {
            return;
        }
        self.lag_seams
            .retain(|&seam| seam < head || seam >= tail_start);
        if self
            .lag_overflow
            .is_some_and(|(first, last)| first >= head && last < tail_start)
        {
            self.lag_overflow = None;
        }
        if let Some((_, last)) = self.lag_overflow.as_mut() {
            *last = at;
        } else if self.lag_seams.last() != Some(&at) {
            if self.lag_seams.len() < MAX_LAG_SEAMS {
                self.lag_seams.push(at);
            } else {
                self.lag_overflow = Some((at, at));
            }
        }
    }

    fn add_lagged_count(&mut self, skipped: u64) {
        self.lagged_chunks = self.lagged_chunks.saturating_add(skipped);
        self.unreported_lagged_chunks = self.unreported_lagged_chunks.saturating_add(skipped);
    }

    pub(crate) fn lagged_chunks(&self) -> u64 {
        self.lagged_chunks
    }

    pub(crate) fn record_incomplete_capture(&mut self) {
        self.capture_incomplete = true;
        self.unreported_capture_incomplete = true;
        self.start_offset = None;
        self.stream_ranges = None;
    }

    pub(crate) fn output_is_exact(&self) -> bool {
        self.omitted_bytes == 0 && self.lagged_chunks == 0 && !self.capture_incomplete
    }

    /// Consume the lag count not yet reported by an interim tool response.
    ///
    /// The cumulative `lagged_chunks` value remains available for the final
    /// aggregate, so draining output cannot make a prior gap disappear.
    pub(crate) fn take_unreported_lagged_chunks(&mut self) -> u64 {
        std::mem::take(&mut self.unreported_lagged_chunks)
    }

    /// Append a chunk of bytes to the buffer.
    ///
    /// Bytes are first added to the head until the head budget is full; any
    /// remaining bytes are added to the tail, with older tail bytes being
    /// dropped to preserve the tail budget.
    pub(crate) fn push_chunk(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.max_bytes == 0 {
            self.record_omitted_bytes(chunk.len());
            return;
        }

        // Fill the head budget first, then keep a capped tail.
        let remaining_head = self.head_budget.saturating_sub(self.head.len());
        let head_len = remaining_head.min(chunk.len());
        if head_len > 0 {
            self.head.extend_from_slice(&chunk[..head_len]);
        }
        self.push_to_tail(&chunk[head_len..]);
    }

    pub(crate) fn streamed() -> Self {
        Self { stream_ranges: Some([0..0, 0..0]), ..Self::default() }
    }

    pub(crate) fn push_stream_chunk(&mut self, index: usize, chunk: &[u8]) {
        if let Some(ranges) = &mut self.stream_ranges {
            ranges[index].end += chunk.len() as u64;
        }
        self.push_chunk(chunk);
    }

    pub(crate) fn pending_stream_ranges(&self) -> Option<[std::ops::Range<u64>; 2]> {
        self.pending_report.as_ref()?.stream_ranges.clone()
    }

    pub(crate) fn stream_text(&self, range: &std::ops::Range<u64>) -> Option<String> {
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        if end.checked_sub(start)? > UNIFIED_EXEC_OUTPUT_MAX_BYTES || end > self.retained_stream().total() {
            return None;
        }
        let mut bytes = Vec::new();
        let mut contiguous = true;
        self.retained_stream().visit_since(start, |at, part, joined| {
            if at >= end { return; }
            contiguous &= at == start + bytes.len() && (joined || at == start);
            bytes.extend_from_slice(&part[..part.len().min(end - at)]);
        });
        (contiguous && bytes.len() == end - start).then(|| String::from_utf8(bytes).ok()).flatten()
    }

    pub(crate) fn push_display_notice(&mut self, notice: &[u8]) {
        // These bytes are not present in the cumulative producer artifact.
        self.start_offset = None;
        self.push_chunk(notice);
    }

    /// Display ordering no longer has contiguous coordinates in the raw artifact.
    pub(crate) fn invalidate_output_ranges(&mut self) {
        self.start_offset = None;
        if let Some(report) = self.pending_report.as_mut() {
            report.invalidate_output_ranges();
        }
    }

    pub(crate) fn has_unreported_output(&self) -> bool {
        self.pending_report.is_some() || !self.utf8_tail.is_empty() || self.has_uncollected_output()
    }

    pub(crate) fn has_uncollected_output(&self) -> bool {
        self.retained_bytes() > 0
            || self.unreported_omitted_bytes > 0
            || self.unreported_lagged_chunks > 0
            || self.unreported_capture_incomplete
    }

    /// Keep the in-flight polling receipt with the producer until preparation
    /// completes. Cancelling a polling future leaves this evidence recoverable.
    pub(crate) fn begin_output_report(&mut self) {
        if self.pending_report.is_none() {
            let mut report = Self {
                stream_ranges: self.stream_ranges.as_ref().map(|ranges| {
                    [ranges[0].start..ranges[0].start, ranges[1].start..ranges[1].start]
                }),
                start_offset: self
                    .start_offset
                    .and_then(|start| start.checked_sub(self.utf8_tail.len() as u64)),
                ..Self::default()
            };
            report.push_chunk(&std::mem::take(&mut self.utf8_tail));
            self.pending_report = Some(Box::new(report));
        }
    }

    pub(crate) fn collect_pending_output(&mut self) -> bool {
        self.begin_output_report();
        let mut report = self
            .pending_report
            .take()
            .unwrap_or_else(|| Box::new(Self::default()));
        let meaningful = self.drain_into(&mut report);
        self.pending_report = Some(report);
        meaningful
    }

    pub(crate) fn pending_output(&self) -> Option<&Self> {
        self.pending_report.as_deref()
    }

    pub(crate) fn acknowledge_pending_output(&mut self) {
        if let Some(report) = self.pending_report.take() {
            self.utf8_tail = report.utf8_tail;
        }
    }

    pub(crate) fn projected_pending_output(
        &mut self,
        closed: bool,
        suffix: &[u8],
    ) -> (Vec<u8>, Option<OutputChunkRanges>) {
        let Some(report) = self.pending_report.as_mut() else {
            return (Vec::new(), None);
        };
        let raw = report.to_bytes_with_loss_notice(suffix);
        let mut output = match report.display_bytes(&raw) {
            Cow::Borrowed(_) => raw,
            Cow::Owned(projected) => projected,
        };
        let mut ranges = report.output_ranges();
        report.utf8_tail.clear();
        if !closed && suffix.is_empty() {
            // Validate only the suffix: prior invalid bytes must remain lossy
            // errors, not cause a genuinely incomplete final character to flush.
            let mut offset = output.len().saturating_sub(4);
            while offset < output.len() {
                match std::str::from_utf8(&output[offset..]) {
                    Ok(_) => break,
                    Err(error) => {
                        offset += error.valid_up_to();
                        if let Some(length) = error.error_len() {
                            offset += length;
                        } else {
                            report.utf8_tail.extend_from_slice(&output[offset..]);
                            output.truncate(offset);
                            if let Some(ranges) = &mut ranges {
                                ranges.range.end -= report.utf8_tail.len() as u64;
                            }
                            break;
                        }
                    }
                }
            }
        }
        (output, ranges)
    }

    pub(crate) fn output_ranges(&self) -> Option<OutputChunkRanges> {
        let start = self.start_offset?;
        let end = start
            .checked_add(self.retained_bytes() as u64)?
            .checked_add(self.omitted_bytes as u64)?;
        let gap_start = start.checked_add(self.head.len() as u64)?;
        Some(OutputChunkRanges {
            range: start..end,
            gap: (self.omitted_bytes > 0)
                .then_some(gap_start..gap_start.checked_add(self.omitted_bytes as u64)?),
        })
    }

    fn tail_start(&self) -> usize {
        self.head.len().saturating_add(self.unreported_omitted_bytes)
    }

    pub(crate) fn stream_layout(&self) -> StreamLayout {
        StreamLayout {
            capture_incomplete: self.capture_incomplete,
            head: self.head.len(),
            omitted: self.omitted_bytes,
            lag_seams: self.lag_seams.clone(),
            lag_overflow: self.lag_overflow,
        }
    }

    /// Retained bytes of an undrained cumulative stream buffer.
    pub(super) fn retained_stream(&self) -> RetainedStream<'_> {
        let (front, back) = self.tail.as_slices();
        RetainedStream {
            head: &self.head,
            capture_incomplete: self.capture_incomplete,
            tail: [front, back],
            omitted: self.omitted_bytes,
            lag_seams: &self.lag_seams,
            lag_overflow: self.lag_overflow,
        }
    }

    /// Drain into another bounded buffer without turning omission notices into
    /// output bytes. Returns whether this batch contains meaningful progress.
    pub(crate) fn drain_into(&mut self, target: &mut Self) -> bool {
        match (&mut self.stream_ranges, &mut target.stream_ranges) {
            (Some(source), Some(target)) => {
                for (source, target) in source.iter_mut().zip(target) {
                    target.end = source.end;
                    source.start = source.end;
                }
            }
            _ => target.stream_ranges = None,
        }
        let target_start = target.retained_bytes().saturating_add(target.unreported_omitted_bytes);
        let omitted = self.take_unreported_omitted_bytes();
        let lagged = self.take_unreported_lagged_chunks();
        let capture_incomplete = std::mem::take(&mut self.unreported_capture_incomplete);
        let consumed = (self.retained_bytes() as u64).checked_add(omitted as u64);
        if self.start_offset.is_none() {
            target.start_offset = None;
        }
        self.start_offset = self
            .start_offset
            .and_then(|start| start.checked_add(consumed?));
        let meaningful = omitted > 0
            || lagged > 0
            || capture_incomplete
            || self
                .head
                .iter()
                .chain(self.tail.iter())
                .any(|byte| !byte.is_ascii_whitespace());
        target.push_chunk(&self.head);
        if omitted > 0 {
            // A source gap must remain at the target's head/tail seam. Freeze
            // a partially filled head and discard the pre-gap tail so bytes
            // from opposite sides cannot be joined into fabricated output.
            target.head_budget = target.head.len();
            target.record_omitted_bytes(omitted.saturating_add(target.tail.len()));
            target.tail.clear();
        }
        let (front, back) = self.tail.as_slices();
        target.push_chunk(front);
        target.push_chunk(back);
        for seam in self.lag_seams.drain(..) {
            target.add_loss_seam(target_start.saturating_add(seam));
        }
        if let Some((first, last)) = self.lag_overflow.take() {
            // Once inner seam positions are lost, a larger target must not
            // accidentally claim that this span is contiguous.
            let first = target_start.saturating_add(first);
            let last = target_start.saturating_add(last);
            target.lag_overflow = Some((target.lag_overflow.map_or(first, |(at, _)| at), last));
        }
        target.add_lagged_count(lagged);
        if capture_incomplete {
            target.record_incomplete_capture();
        }
        self.head.clear();
        self.tail.clear();
        meaningful
    }




    /// Snapshot output, formatting a retention notice only when bytes were lost.
    /// Reserve space for an optional trailing loss notice in the same allocation.
    pub(crate) fn to_bytes_with_loss_notice(&self, suffix: &[u8]) -> Vec<u8> {
        let marker = if self.omitted_bytes > 0 {
            omitted_output_marker(self.omitted_bytes)
        } else {
            Vec::new()
        };
        let mut output = self.to_bytes_with_markers(&marker, suffix);
        if self.capture_incomplete {
            output.extend_from_slice(INCOMPLETE_CAPTURE_MARKER);
        }
        output
    }

    pub(crate) fn display_bytes<'a>(&self, snapshot: &'a [u8]) -> Cow<'a, [u8]> {
        display_bytes(
            snapshot,
            self.head.len(),
            self.omitted_bytes,
            &self.lag_seams,
            self.lag_overflow,
        )
    }

    fn to_bytes_with_markers(&self, omission_marker: &[u8], suffix: &[u8]) -> Vec<u8> {
        let omission_marker = if self.omitted_bytes > 0 {
            omission_marker
        } else {
            &[]
        };
        let mut out = Vec::with_capacity(
            self.retained_bytes()
                .saturating_add(omission_marker.len())
                .saturating_add(suffix.len()),
        );
        out.extend_from_slice(&self.head);
        out.extend_from_slice(omission_marker);
        let (front, back) = self.tail.as_slices();
        out.extend_from_slice(front);
        out.extend_from_slice(back);
        out.extend_from_slice(suffix);
        out
    }



    fn push_to_tail(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.tail_budget == 0 {
            self.record_omitted_bytes(chunk.len());
            return;
        }

        if chunk.len() >= self.tail_budget {
            // This single chunk is larger than the whole tail budget. Keep only the last
            // tail_budget bytes and drop everything else.
            let start = chunk.len().saturating_sub(self.tail_budget);
            let kept = &chunk[start..];
            let dropped = chunk.len().saturating_sub(kept.len());
            self.record_omitted_bytes(self.tail.len().saturating_add(dropped));
            self.tail.clear();
            self.tail.extend(kept);
            return;
        }

        self.tail.extend(chunk);
        self.trim_tail_to_budget();
    }

    fn trim_tail_to_budget(&mut self) {
        let excess = self.tail.len().saturating_sub(self.tail_budget);
        if excess > 0 {
            drop(self.tail.drain(..excess));
            self.record_omitted_bytes(excess);
        }
    }

    fn record_omitted_bytes(&mut self, omitted: usize) {
        self.omitted_bytes = self.omitted_bytes.saturating_add(omitted);
        self.unreported_omitted_bytes = self.unreported_omitted_bytes.saturating_add(omitted);
    }
}

/// Producer coordinates of a stream snapshot taken with
/// `to_bytes_with_loss_notice(&[])`, so a retired process rescans it exactly.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StreamLayout {
    capture_incomplete: bool,
    head: usize,
    omitted: usize,
    lag_seams: Vec<usize>,
    lag_overflow: Option<(usize, usize)>,
}

impl StreamLayout {
    pub(super) fn display_bytes<'a>(&self, snapshot: &'a [u8]) -> Cow<'a, [u8]> {
        display_bytes(
            snapshot,
            self.head,
            self.omitted,
            &self.lag_seams,
            self.lag_overflow,
        )
    }
}

/// Keep the raw snapshot and its coordinates unchanged. At a loss seam,
/// finalize an incomplete prefix independently of any later continuation.
fn display_bytes<'a>(
    snapshot: &'a [u8],
    head: usize,
    omitted: usize,
    seams: &[usize],
    overflow: Option<(usize, usize)>,
) -> Cow<'a, [u8]> {
    if seams.is_empty() && overflow.is_none() {
        return Cow::Borrowed(snapshot);
    }
    let tail_start = head.saturating_add(omitted);
    let marker = (omitted != 0)
        .then(|| omitted_output_marker(omitted).len())
        .unwrap_or(0);
    let seam_offset = |seam: usize| {
        if seam < head {
            seam
        } else if seam <= tail_start {
            head + marker
        } else {
            seam - omitted + marker
        }
        .min(snapshot.len())
    };
    let mut projected = Vec::new();
    let mut start = 0;
    for end in seams
        .iter()
        .copied()
        .chain(overflow.map(|(first, _)| first))
        .map(seam_offset)
    {
        if end <= start || !snapshot.get(end).is_some_and(|byte| byte & 0xc0 == 0x80) {
            continue;
        }
        projected.extend_from_slice(String::from_utf8_lossy(&snapshot[start..end]).as_bytes());
        start = end;
    }
    if let Some((first, last)) = overflow {
        // Intermediate seam positions have been coalesced. Preserve ASCII but
        // don't allow any multibyte scalar to span an unknown boundary.
        let first = seam_offset(first).max(start);
        let last = seam_offset(last);
        if first < last {
            projected
                .extend_from_slice(String::from_utf8_lossy(&snapshot[start..first]).as_bytes());
            for byte in &snapshot[first..last] {
                if byte.is_ascii() {
                    projected.push(*byte);
                } else {
                    projected.extend_from_slice("�".as_bytes());
                }
            }
            start = last;
        }
    }
    if start == 0 {
        Cow::Borrowed(snapshot)
    } else {
        projected.extend_from_slice(&snapshot[start..]);
        Cow::Owned(projected)
    }
}

/// Retained bytes of a cumulative stream in producer coordinates.
pub(super) struct RetainedStream<'a> {
    capture_incomplete: bool,
    head: &'a [u8],
    tail: [&'a [u8]; 2],
    omitted: usize,
    lag_seams: &'a [usize],
    lag_overflow: Option<(usize, usize)>,
}

impl<'a> RetainedStream<'a> {
    pub(super) fn frozen(snapshot: &'a [u8], layout: &'a StreamLayout) -> Self {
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

    fn tail_start(&self) -> usize {
        self.head.len().saturating_add(self.omitted)
    }

    pub(super) fn total(&self) -> usize {
        self.tail_start()
            .saturating_add(self.tail[0].len())
            .saturating_add(self.tail[1].len())
    }

    /// Whether a scan from producer position `after` examines lost bytes: an
    /// omission ending after it, or a lag seam at or after it. A seam belongs
    /// to the scan that examines the byte following it, so a cursor chain
    /// reports it once; at the end of closed output it stays visible, as exit
    /// does. Overflowed seams are reported conservatively.
    pub(super) fn lost_since(&self, after: usize, closed: bool) -> bool {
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
    pub(super) fn visit_since(&self, from: usize, mut visit: impl FnMut(usize, &[u8], bool)) -> usize {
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


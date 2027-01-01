//! The capped head/tail buffer, its pending report and its loss seams.

mod retained_stream;

use crate::unified_exec::UNIFIED_EXEC_OUTPUT_MAX_BYTES;
use crate::unified_exec::utf8_chunks::complete_utf8_prefix_len;
use codex_utils_output_truncation::OUTPUT_TRUNCATED_START;
use std::borrow::Cow;
use std::collections::VecDeque;
pub(crate) use retained_stream::StreamLayout;
pub(super) use retained_stream::RetainedStream;

/// Absolute byte coordinates in the process-owned cumulative output artifact.
/// Notices inserted for display are not counted as producer bytes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutputChunkRanges {
    pub(crate) range: std::ops::Range<u64>,
    pub(crate) gap: Option<std::ops::Range<u64>>,
}

pub(super) fn omitted_output_marker(omitted_bytes: usize) -> Vec<u8> {
    format!(
        "\n{OUTPUT_TRUNCATED_START}: {omitted_bytes} byte(s) omitted from the middle by the output retention limit]\n"
    )
    .into_bytes()
}

/// A capped buffer that preserves a stable prefix ("head") and suffix ("tail"),
/// dropping the middle once it exceeds the configured maximum. The buffer is
/// symmetric meaning 50% of the capacity is allocated to the head and 50% is
/// allocated to the tail.
#[derive(Debug)]
pub(crate) struct HeadTailBuffer {
    pending_report: Option<Box<HeadTailBuffer>>,
    // A watchdog wake can arrive between polls. Carry it through the same
    // drain and acknowledgement as output, but never as producer bytes.
    pending_silence: bool,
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
            pending_silence: false,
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
            capture_incomplete: false,
            unreported_capture_incomplete: false,
            lag_seams: Vec::new(),
            lag_overflow: None,
        }
    }

    /// Total bytes currently retained by the buffer (head + tail).
    pub(crate) fn retained_bytes(&self) -> usize {
        self.head.len().saturating_add(self.tail.len())
    }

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

    pub(crate) fn record_incomplete_capture(&mut self) {
        self.capture_incomplete = true;
        self.unreported_capture_incomplete = true;
        self.start_offset = None;
        self.stream_ranges = None;
    }

    /// A complete display can still differ from the raw producer order.
    /// Only undrained cumulative snapshots require both guarantees.
    pub(super) fn raw_snapshot_is_exact(&self) -> bool {
        self.start_offset == Some(0) && self.output_is_exact()
    }

    pub(crate) fn output_is_exact(&self) -> bool {
        self.omitted_bytes == 0 && !self.capture_incomplete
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

    pub(super) fn report_silence(&mut self) {
        self.pending_silence = true;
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
            || self.pending_silence
            || self.unreported_omitted_bytes > 0
            || self.unreported_capture_incomplete
    }

    pub(super) fn has_meaningful_output(&self) -> bool {
        self.unreported_omitted_bytes > 0
            || self.pending_silence
            || self.unreported_capture_incomplete
            || self
                .head
                .iter()
                .chain(self.tail.iter())
                .any(|byte| !byte.is_ascii_whitespace())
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

    /// The end of what is retained, without collecting it.
    pub(crate) fn latest_bytes(&self, max_bytes: usize) -> Vec<u8> {
        let retained = self.retained_bytes();
        self.head.iter().chain(&self.tail).skip(retained.saturating_sub(max_bytes)).copied().collect()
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
    ) -> (Vec<u8>, Option<OutputChunkRanges>) {
        let Some(report) = self.pending_report.as_mut() else {
            return (Vec::new(), None);
        };
        let raw = report.to_bytes_with_loss_notice();
        let mut output = match report.display_bytes(&raw) {
            Cow::Borrowed(_) => raw,
            Cow::Owned(projected) => projected,
        };
        let mut ranges = report.output_ranges();
        report.utf8_tail.clear();
        if !closed {
            // Validate only the suffix: prior invalid bytes must remain lossy
            // errors, not cause a genuinely incomplete final character to flush.
            let suffix = output.len().saturating_sub(4);
            let complete = suffix + complete_utf8_prefix_len(&output[suffix..]);
            if complete < output.len() {
                report.utf8_tail.extend_from_slice(&output[complete..]);
                output.truncate(complete);
                if let Some(ranges) = &mut ranges {
                    ranges.range.end -= report.utf8_tail.len() as u64;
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
        let meaningful = self.has_meaningful_output();
        target.pending_silence |= std::mem::take(&mut self.pending_silence);
        let omitted = self.take_unreported_omitted_bytes();
        let capture_incomplete = std::mem::take(&mut self.unreported_capture_incomplete);
        let consumed = (self.retained_bytes() as u64).checked_add(omitted as u64);
        if self.start_offset.is_none() {
            target.start_offset = None;
        }
        self.start_offset = self
            .start_offset
            .and_then(|start| start.checked_add(consumed?));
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
        if capture_incomplete {
            target.record_incomplete_capture();
        }
        self.head.clear();
        self.tail.clear();
        meaningful
    }

    /// Snapshot output, formatting a retention notice only when bytes were lost.
    pub(crate) fn to_bytes_with_loss_notice(&self) -> Vec<u8> {
        let marker = if self.omitted_bytes > 0 {
            omitted_output_marker(self.omitted_bytes)
        } else {
            Vec::new()
        };
        let mut output = Vec::with_capacity(self.retained_bytes().saturating_add(marker.len()));
        output.extend_from_slice(&self.head);
        output.extend_from_slice(&marker);
        let (front, back) = self.tail.as_slices();
        output.extend_from_slice(front);
        output.extend_from_slice(back);
        if self.capture_incomplete {
            output.extend_from_slice(INCOMPLETE_CAPTURE_MARKER);
        }
        output
    }

    /// Like `to_bytes_with_loss_notice`, without the partial UTF-8 scalars that the
    /// omission can leave on both sides of its marker.
    pub(crate) fn to_text_bytes(&self) -> Vec<u8> {
        if self.omitted_bytes == 0 {
            return self.to_bytes_with_loss_notice();
        }
        let mut output = self.head[..complete_utf8_prefix_len(&self.head)].to_vec();
        output.extend_from_slice(&omitted_output_marker(self.omitted_bytes));
        let continuation = self.tail.iter().take(3).take_while(|byte| **byte & 0xc0 == 0x80).count();
        output.extend(self.tail.iter().skip(continuation));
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

        // Evict before extending so a full tail never grows for bytes it
        // immediately discards. This branch has chunk.len() < tail_budget.
        let excess = self.tail.len().saturating_sub(self.tail_budget - chunk.len());
        if excess > 0 {
            drop(self.tail.drain(..excess));
            self.record_omitted_bytes(excess);
        }
        self.tail.extend(chunk);
    }

    fn record_omitted_bytes(&mut self, omitted: usize) {
        self.omitted_bytes = self.omitted_bytes.saturating_add(omitted);
        self.unreported_omitted_bytes = self.unreported_omitted_bytes.saturating_add(omitted);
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
    let marker = if omitted != 0 { omitted_output_marker(omitted).len() } else { 0 };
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

//! Line-based tag block parsing for streamed text.
//!
//! A tag must appear alone on a line and outside a Markdown code fence. Only
//! still-ambiguous tag lines are buffered; ordinary text is emitted as slices.

pub(crate) const MAX_TAG_LINE_BYTES: usize = 8 * 1024;
const MAX_REUSABLE_TAG_BUFFER_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TagSpec<T> {
    pub(crate) open: &'static str,
    pub(crate) close: &'static str,
    pub(crate) tag: T,
}

pub(crate) enum TaggedLineSegment<'a, T> {
    Normal(&'a str),
    TagStart(T),
    TagDelta(T, &'a str),
    TagEnd(T),
    TagUnterminated(T),
}

/// Stateful line parser that splits input into normal text vs tag blocks.
#[derive(Debug)]
pub(crate) struct TaggedLineParser<T>
where
    T: Copy + Eq,
{
    specs: Vec<TagSpec<T>>,
    active_tag: Option<T>,
    detect_tag: bool,
    pending_cr: bool,
    line_buffer: String,
    slug_start: usize,
    fence: Option<Fence>,
    fence_line: FenceLine,
}

impl<T> TaggedLineParser<T>
where
    T: Copy + Eq,
{
    pub(crate) fn new(specs: Vec<TagSpec<T>>) -> Self {
        Self {
            specs,
            active_tag: None,
            detect_tag: true,
            pending_cr: false,
            line_buffer: String::new(),
            slug_start: 0,
            fence: None,
            fence_line: FenceLine::Indent(0),
        }
    }

    pub(crate) fn parse(&mut self, mut delta: &str, mut emit: impl FnMut(TaggedLineSegment<'_, T>)) {
        if delta.is_empty() {
            return;
        }
        if std::mem::take(&mut self.pending_cr) {
            if let Some(rest) = delta.strip_prefix('\n') {
                self.finish_line("\r\n", &mut emit);
                delta = rest;
            } else {
                self.finish_line("\r", &mut emit);
            }
        }

        while !delta.is_empty() {
            let body_end = delta.find(['\r', '\n']).unwrap_or(delta.len());
            let (body, tail) = delta.split_at(body_end);
            self.fence_line.observe(body, self.fence);
            if self.detect_tag && self.fence.is_none() {
                self.parse_tag_line_chunk(body, &mut emit);
            } else {
                self.emit_text(body, &mut emit);
            }

            if tail.is_empty() {
                break;
            }
            if tail == "\r" {
                // The LF of a CRLF pair may arrive in the next chunk.
                self.pending_cr = true;
                break;
            }

            let ending_len = if tail.starts_with("\r\n") { 2 } else { 1 };
            let (ending, rest) = tail.split_at(ending_len);
            self.finish_line(ending, &mut emit);
            delta = rest;
        }
    }

    pub(crate) fn finish(&mut self, mut emit: impl FnMut(TaggedLineSegment<'_, T>)) {
        if std::mem::take(&mut self.pending_cr) {
            self.finish_line("\r", &mut emit);
        } else if !self.line_buffer.is_empty() {
            self.finish_tag_line("", &mut emit);
        }
        if let Some(tag) = self.active_tag.take() {
            emit(TaggedLineSegment::TagUnterminated(tag));
        }
        self.detect_tag = true;
        self.fence = None;
        self.fence_line = FenceLine::Indent(0);
    }

    fn finish_line(&mut self, ending: &str, emit: &mut impl FnMut(TaggedLineSegment<'_, T>)) {
        if self.detect_tag && self.fence.is_none() {
            self.finish_tag_line(ending, emit);
        } else {
            self.emit_text(ending, emit);
        }
        self.fence = self.fence_line.finish(self.fence);
        self.fence_line = FenceLine::Indent(0);
        self.detect_tag = true;
    }

    fn parse_tag_line_chunk(&mut self, line: &str, emit: &mut impl FnMut(TaggedLineSegment<'_, T>)) {
        let carried_bytes = self.line_buffer.len();
        for ch in line.chars() {
            if self.line_buffer.len() + ch.len_utf8() > MAX_TAG_LINE_BYTES {
                self.emit_non_tag_line_chunk(carried_bytes, line, emit);
                return;
            }
            self.line_buffer.push(ch);
            if ch.is_whitespace() {
                let before_char = self.line_buffer.len() - ch.len_utf8();
                if self.slug_start == before_char {
                    self.slug_start = self.line_buffer.len();
                    continue;
                }
                let before_whitespace = &self.line_buffer[self.slug_start..before_char];
                // Only complete tags may have trailing whitespace. Once its first
                // character is accepted, check the tail without rescanning padding.
                if before_whitespace.ends_with(char::is_whitespace)
                    || self.match_open(before_whitespace).is_some()
                    || self.match_close(before_whitespace).is_some()
                {
                    continue;
                }
            }
            if self.is_tag_prefix(&self.line_buffer[self.slug_start..]) {
                continue;
            }
            self.emit_non_tag_line_chunk(carried_bytes, line, emit);
            return;
        }
    }

    fn emit_non_tag_line_chunk(
        &mut self,
        carried_bytes: usize,
        line: &str,
        emit: &mut impl FnMut(TaggedLineSegment<'_, T>),
    ) {
        self.emit_text(&self.line_buffer[..carried_bytes], emit);
        self.emit_text(line, emit);
        self.reset_tag_line();
        self.detect_tag = false;
    }

    fn finish_tag_line(&mut self, ending: &str, emit: &mut impl FnMut(TaggedLineSegment<'_, T>)) {
        let slug = self.line_buffer.trim();
        if let Some(tag) = self.match_open(slug)
            && self.active_tag.is_none()
        {
            emit(TaggedLineSegment::TagStart(tag));
            self.active_tag = Some(tag);
        } else if let Some(tag) = self.match_close(slug)
            && self.active_tag == Some(tag)
        {
            emit(TaggedLineSegment::TagEnd(tag));
            self.active_tag = None;
        } else {
            self.emit_text(&self.line_buffer, emit);
            self.emit_text(ending, emit);
        }
        self.reset_tag_line();
    }

    fn reset_tag_line(&mut self) {
        // Reuse small candidates without retaining unusually long indentation or padding.
        if self.line_buffer.capacity() > MAX_REUSABLE_TAG_BUFFER_CAPACITY {
            self.line_buffer = String::new();
        } else {
            self.line_buffer.clear();
        }
        self.slug_start = 0;
    }

    fn emit_text(&self, text: &str, emit: &mut impl FnMut(TaggedLineSegment<'_, T>)) {
        if !text.is_empty() {
            emit(match self.active_tag {
                Some(tag) => TaggedLineSegment::TagDelta(tag, text),
                None => TaggedLineSegment::Normal(text),
            });
        }
    }

    fn is_tag_prefix(&self, slug: &str) -> bool {
        self.specs
            .iter()
            .any(|spec| spec.open.starts_with(slug) || spec.close.starts_with(slug))
    }

    fn match_open(&self, slug: &str) -> Option<T> {
        self.specs
            .iter()
            .find(|spec| spec.open == slug)
            .map(|spec| spec.tag)
    }

    fn match_close(&self, slug: &str) -> Option<T> {
        self.specs
            .iter()
            .find(|spec| spec.close == slug)
            .map(|spec| spec.tag)
    }
}

#[derive(Debug, Clone, Copy)]
struct Fence {
    marker: u8,
    len: usize,
}

/// Fence-line syntax at the current text level (no Markdown container parsing).
/// Carries only enough state to recognize a fence across input chunk boundaries.
#[derive(Debug, Clone, Copy)]
enum FenceLine {
    Indent(u8),
    Run(Fence),
    Tail(Fence),
    Invalid,
}

impl FenceLine {
    fn observe(&mut self, text: &str, active: Option<Fence>) {
        for byte in text.bytes() {
            *self = match *self {
                Self::Indent(n) if byte == b' ' && n < 3 => Self::Indent(n + 1),
                Self::Indent(_) if (byte == b'`' || byte == b'~')
                    && active.is_none_or(|fence| fence.marker == byte) =>
                {
                    Self::Run(Fence { marker: byte, len: 1 })
                }
                Self::Run(fence) if byte == fence.marker => Self::Run(Fence {
                    len: fence.len.saturating_add(1),
                    ..fence
                }),
                Self::Run(fence) | Self::Tail(fence) => match active {
                    Some(open) if fence.len < open.len => Self::Invalid,
                    Some(_) => match byte {
                        b' ' | b'\t' => Self::Tail(fence),
                        _ => Self::Invalid,
                    },
                    None if fence.len < 3 || (fence.marker == b'`' && byte == b'`') => {
                        Self::Invalid
                    }
                    None => Self::Tail(fence),
                },
                Self::Indent(_) | Self::Invalid => Self::Invalid,
            };
            if matches!(self, Self::Invalid)
                || (active.is_none() && matches!(self, Self::Tail(Fence { marker: b'~', .. })))
            {
                // A tilde opener's info string has no delimiter restriction.
                break;
            }
        }
    }

    fn finish(self, active: Option<Fence>) -> Option<Fence> {
        match self {
            Self::Run(fence) | Self::Tail(fence)
                if fence.len >= active.map_or(3, |open| open.len) =>
            {
                active.is_none().then_some(fence)
            }
            _ => active,
        }
    }
}


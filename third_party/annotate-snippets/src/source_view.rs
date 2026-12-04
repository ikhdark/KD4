//! Common source-column mapping for snippet conversion and display.
use std::{
    fmt::{self, Write},
    ops::Range,
};

use unicode_width::UnicodeWidthChar;

use crate::display_list::Margin;

pub(crate) fn char_width(ch: char, column: usize) -> usize {
    match ch {
        '\t' => 4 - column % 4,
        _ => ch.width().unwrap_or(0),
    }
}

pub(crate) fn width(text: &str) -> usize {
    text.chars().fold(0, |col, ch| col + char_width(ch, col))
}

pub(crate) struct SourceView {
    bytes: Range<usize>,
    columns: Range<usize>,
    width: usize,
    left_cut: bool,
    right_cut: bool,
}

impl SourceView {
    pub(crate) fn new(text: &str, width: usize, margin: Option<Margin>) -> Self {
        let (left, right) = margin.map_or((0, width), |margin| margin.bounds(width));
        let left_cut = left > 0;
        let right_cut = right < width;
        if !(left_cut || right_cut) {
            return Self {
                bytes: 0..text.len(),
                columns: 0..width,
                width,
                left_cut,
                right_cut,
            };
        }

        // Ellipses replace columns at the edge, rather than moving the
        // viewport or consuming bytes/scalars as if they were columns.
        let start = left.saturating_add(3 * usize::from(left_cut));
        let end = right.saturating_sub(3 * usize::from(right_cut));
        let mut seen = 0;
        let mut retained = None;
        for (i, ch) in text.char_indices() {
            let next = seen + char_width(ch, seen);
            if next > end {
                break;
            }
            if seen >= start && (seen != next || retained.is_some() || !left_cut) {
                let (bytes, columns) = retained.get_or_insert((i..i, seen..seen));
                bytes.end = i + ch.len_utf8();
                columns.end = next;
            }
            seen = next;
        }
        let (bytes, columns) = retained.unwrap_or((0..0, start..start));
        Self {
            bytes,
            columns,
            width,
            left_cut,
            right_cut,
        }
    }

    /// Intersect a marker with the retained columns. An entirely hidden span
    /// keeps its label but has no caret pointing at unrelated visible text.
    pub(crate) fn project(&self, start: usize, end: usize) -> (usize, usize) {
        let left = self.columns.start;
        let right = if self.columns.end == self.width && !self.right_cut {
            // An insertion point or line terminator at EOL can occupy a
            // virtual cell just beyond the last character.
            self.width + 1
        } else {
            self.columns.end
        };
        let start = start.max(left);
        let end = end.min(right);
        if end <= start {
            return (0, 0);
        }
        let prefix = 3 * usize::from(self.left_cut);
        (prefix + (start - left), prefix + (end - left))
    }

    pub(crate) fn write(&self, source: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.left_cut {
            f.write_str("...")?;
        }
        let text = &source[self.bytes.clone()];
        if text.contains('\t') {
            let mut column = self.columns.start;
            for ch in text.chars() {
                let size = char_width(ch, column);
                if ch == '\t' {
                    f.write_str(&"    "[..size])?;
                } else {
                    f.write_char(ch)?;
                }
                column += size;
            }
        } else {
            f.write_str(text)?;
        }
        if self.right_cut {
            f.write_str("...")?;
        }
        Ok(())
    }
}

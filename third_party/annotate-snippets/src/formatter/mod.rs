use std::{
    fmt::{self, Display, Write},
    ops::Deref,
};

use unicode_width::UnicodeWidthStr;

pub mod style;

use self::style::{Style, StyleClass, Stylesheet};

#[cfg(feature = "color")]
use crate::stylesheets::color::AnsiTermStylesheet;
use crate::{
    display_list::*,
    source_view::{self, SourceView},
    stylesheets::no_color::NoColorStylesheet,
};

enum ResolvedStyle<'a> {
    Borrowed(&'a dyn Style),
    Owned(Box<dyn Style>),
}

impl<'a> Deref for ResolvedStyle<'a> {
    type Target = dyn Style + 'a;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(style) => *style,
            Self::Owned(style) => &**style,
        }
    }
}

fn decimal_width(mut n: usize) -> usize {
    let mut width = 1;
    while n >= 10 {
        n /= 10;
        width += 1;
    }
    width
}

fn format_repeat_char(c: char, n: usize, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    for _ in 0..n {
        f.write_char(c)?;
    }
    Ok(())
}

#[inline]
fn is_annotation_empty(annotation: &Annotation<'_>) -> bool {
    annotation
        .label
        .iter()
        .all(|fragment| fragment.content.is_empty())
}

#[cfg(feature = "color")]
#[inline]
pub fn get_term_style(color: bool) -> Box<dyn Stylesheet> {
    if color {
        Box::new(AnsiTermStylesheet)
    } else {
        Box::new(NoColorStylesheet)
    }
}

#[cfg(not(feature = "color"))]
#[inline]
pub fn get_term_style(_color: bool) -> Box<dyn Stylesheet> {
    Box::new(NoColorStylesheet)
}

impl<'a> fmt::Display for DisplayList<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut max_lineno = None;
        let mut inline_marks_width = 0;
        for line in &self.body {
            match line {
                DisplayLine::Source {
                    lineno,
                    inline_marks,
                    ..
                } => {
                    max_lineno = max_lineno.max(*lineno);
                    inline_marks_width = inline_marks_width.max(inline_marks.len());
                }
                DisplayLine::Fold { inline_marks } => {
                    inline_marks_width = inline_marks_width.max(inline_marks.len());
                }
                _ => {}
            }
        }
        let lineno_width = max_lineno.map_or(0, |lineno| {
            if self.anonymized_line_numbers {
                Self::ANONYMIZED_LINE_NUM.len()
            } else {
                decimal_width(lineno)
            }
        });

        for (i, line) in self.body.iter().enumerate() {
            let label_continues = self
                .body
                .get(i + 1)
                .map_or(false, |next| match (line, next) {
                    (
                        DisplayLine::Raw(DisplayRawLine::Annotation {
                            annotation,
                            source_aligned,
                            ..
                        }),
                        DisplayLine::Raw(DisplayRawLine::Annotation {
                            annotation: other,
                            source_aligned: other_aligned,
                            continuation: true,
                        }),
                    ) => {
                        source_aligned == other_aligned
                            && annotation.annotation_type == other.annotation_type
                            && annotation.id == other.id
                    }
                    (
                        DisplayLine::Source {
                            line: DisplaySourceLine::Annotation { range, .. },
                            ..
                        },
                        DisplayLine::Source {
                            line:
                                DisplaySourceLine::Annotation {
                                    range: other,
                                    annotation_part: DisplayAnnotationPart::LabelContinuation,
                                    ..
                                },
                            ..
                        },
                    ) => range == other,
                    _ => false,
                });
            self.format_line(line, lineno_width, inline_marks_width, label_continues, f)?;
            if i + 1 < self.body.len() {
                f.write_char('\n')?;
            }
        }
        Ok(())
    }
}

impl<'a> DisplayList<'a> {
    const ANONYMIZED_LINE_NUM: &'static str = "LL";
    const ERROR_TXT: &'static str = "error";
    const HELP_TXT: &'static str = "help";
    const INFO_TXT: &'static str = "info";
    const NOTE_TXT: &'static str = "note";
    const WARNING_TXT: &'static str = "warning";

    #[inline]
    fn format_annotation_type(
        annotation_type: &DisplayAnnotationType,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match annotation_type {
            DisplayAnnotationType::Error => f.write_str(Self::ERROR_TXT),
            DisplayAnnotationType::Help => f.write_str(Self::HELP_TXT),
            DisplayAnnotationType::Info => f.write_str(Self::INFO_TXT),
            DisplayAnnotationType::Note => f.write_str(Self::NOTE_TXT),
            DisplayAnnotationType::Warning => f.write_str(Self::WARNING_TXT),
            DisplayAnnotationType::None => Ok(()),
        }
    }

    fn annotation_type_len(annotation_type: &DisplayAnnotationType) -> usize {
        match annotation_type {
            DisplayAnnotationType::Error => Self::ERROR_TXT.len(),
            DisplayAnnotationType::Help => Self::HELP_TXT.len(),
            DisplayAnnotationType::Info => Self::INFO_TXT.len(),
            DisplayAnnotationType::Note => Self::NOTE_TXT.len(),
            DisplayAnnotationType::Warning => Self::WARNING_TXT.len(),
            DisplayAnnotationType::None => 0,
        }
    }

    fn get_style(&self, class: StyleClass) -> ResolvedStyle<'_> {
        if let Some(style) = self.stylesheet.borrowed_style(class) {
            ResolvedStyle::Borrowed(style)
        } else {
            ResolvedStyle::Owned(self.stylesheet.get_style(class))
        }
    }

    fn get_annotation_style(&self, annotation_type: &DisplayAnnotationType) -> ResolvedStyle<'_> {
        self.get_style(match annotation_type {
            DisplayAnnotationType::Error => StyleClass::Error,
            DisplayAnnotationType::Warning => StyleClass::Warning,
            DisplayAnnotationType::Info => StyleClass::Info,
            DisplayAnnotationType::Note => StyleClass::Note,
            DisplayAnnotationType::Help => StyleClass::Help,
            DisplayAnnotationType::None => StyleClass::None,
        })
    }

    fn format_label(
        &self,
        label: &[DisplayTextFragment<'_>],
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let mut emphasis = None;
        for fragment in label {
            match fragment.style {
                DisplayTextStyle::Regular => fragment.content.fmt(f)?,
                DisplayTextStyle::Emphasis => emphasis
                    .get_or_insert_with(|| self.get_style(StyleClass::Emphasis))
                    .paint(fragment.content, f)?,
            }
        }
        Ok(())
    }

    fn format_annotation(
        &self,
        annotation: &Annotation<'_>,
        continuation: bool,
        in_source: bool,
        label_continues: bool,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        let formatted_len = Self::annotation_type_len(&annotation.annotation_type)
            + annotation.id.map_or(0, |id| 2 + id.width());
        if continuation {
            if formatted_len != 0 {
                format_repeat_char(' ', formatted_len + 2, f)?;
            }
            return self.format_label(&annotation.label, f);
        }
        if formatted_len == 0 {
            self.format_label(&annotation.label, f)
        } else {
            let color = self.get_annotation_style(&annotation.annotation_type);
            color.paint_with(
                &mut |f| {
                    Self::format_annotation_type(&annotation.annotation_type, f)?;
                    if let Some(id) = &annotation.id {
                        f.write_char('[')?;
                        f.write_str(id)?;
                        f.write_char(']')?;
                    }
                    Ok(())
                },
                f,
            )?;
            if label_continues || !is_annotation_empty(annotation) {
                if in_source {
                    color.paint_with(
                        &mut |f| {
                            f.write_str(": ")?;
                            self.format_label(&annotation.label, f)
                        },
                        f,
                    )?;
                } else {
                    f.write_str(": ")?;
                    self.format_label(&annotation.label, f)?;
                }
            }
            Ok(())
        }
    }

    #[inline]
    fn format_source_line(
        &self,
        line: &DisplaySourceLine<'_>,
        label_continues: bool,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match line {
            DisplaySourceLine::Empty => Ok(()),
            DisplaySourceLine::Content { text, .. } => {
                f.write_char(' ')?;
                if self.margin.is_none() && !text.contains('\t') {
                    f.write_str(text)
                } else {
                    SourceView::new(text, source_view::width(text), self.margin).write(text, f)
                }
            }
            DisplaySourceLine::Annotation {
                range,
                annotation,
                annotation_type,
                annotation_part,
            } => {
                let indent_char = match annotation_part {
                    DisplayAnnotationPart::Standalone => ' ',
                    DisplayAnnotationPart::LabelContinuation => ' ',
                    DisplayAnnotationPart::Consequitive => ' ',
                    DisplayAnnotationPart::MultilineStart => '_',
                    DisplayAnnotationPart::MultilineEnd => '_',
                };
                let mark = match annotation_type {
                    DisplayAnnotationType::Error => '^',
                    DisplayAnnotationType::Warning => '-',
                    DisplayAnnotationType::Info => '-',
                    DisplayAnnotationType::Note => '-',
                    DisplayAnnotationType::Help => '-',
                    DisplayAnnotationType::None => ' ',
                };
                let color = self.get_annotation_style(annotation_type);
                let indent_length = match annotation_part {
                    DisplayAnnotationPart::LabelContinuation => range.1,
                    DisplayAnnotationPart::Consequitive => range.1,
                    _ => range.0.min(range.1),
                };

                let indent = indent_length.checked_add(1).ok_or(fmt::Error)?;
                color.paint_with(
                    &mut |f| {
                        // A hidden anchor retains its label but not an
                        // underline that could point to unrelated code.
                        let indent_char = if range.1 == 0 { ' ' } else { indent_char };
                        format_repeat_char(indent_char, indent, f)?;
                        format_repeat_char(mark, range.1 - indent_length, f)
                    },
                    f,
                )?;

                if label_continues || !is_annotation_empty(annotation) {
                    f.write_char(' ')?;
                    color.paint_with(
                        &mut |f| {
                            self.format_annotation(
                                annotation,
                                annotation_part == &DisplayAnnotationPart::LabelContinuation,
                                true,
                                label_continues,
                                f,
                            )
                        },
                        f,
                    )?;
                }

                Ok(())
            }
        }
    }

    #[inline]
    fn format_raw_line(
        &self,
        line: &DisplayRawLine<'_>,
        lineno_width: usize,
        label_continues: bool,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match line {
            DisplayRawLine::Origin {
                path,
                pos,
                header_type,
            } => {
                let header_sigil = match header_type {
                    DisplayHeaderType::Initial => "-->",
                    DisplayHeaderType::Continuation => ":::",
                };
                let lineno_color = self.get_style(StyleClass::LineNo);

                if let Some((line, column)) = pos {
                    format_repeat_char(' ', lineno_width, f)?;
                    lineno_color.paint(header_sigil, f)?;
                    f.write_char(' ')?;
                    path.fmt(f)?;
                    f.write_char(':')?;
                    line.fmt(f)?;
                    f.write_char(':')?;
                    column.fmt(f)
                } else {
                    format_repeat_char(' ', lineno_width, f)?;
                    lineno_color.paint(header_sigil, f)?;
                    f.write_char(' ')?;
                    path.fmt(f)
                }
            }
            DisplayRawLine::Annotation {
                annotation,
                source_aligned,
                continuation,
            } => {
                if *source_aligned {
                    if *continuation {
                        format_repeat_char(' ', lineno_width + 3, f)?;
                    } else {
                        let lineno_color = self.get_style(StyleClass::LineNo);
                        format_repeat_char(' ', lineno_width, f)?;
                        f.write_char(' ')?;
                        lineno_color.paint("=", f)?;
                        f.write_char(' ')?;
                    }
                }
                self.format_annotation(annotation, *continuation, false, label_continues, f)
            }
        }
    }

    #[inline]
    fn format_line(
        &self,
        dl: &DisplayLine<'_>,
        lineno_width: usize,
        inline_marks_width: usize,
        label_continues: bool,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        match dl {
            DisplayLine::Source {
                lineno,
                inline_marks,
                line,
            } => {
                let lineno_color = self.get_style(StyleClass::LineNo);
                if self.anonymized_line_numbers && lineno.is_some() {
                    lineno_color.paint_with(
                        &mut |f| {
                            f.write_str(Self::ANONYMIZED_LINE_NUM)?;
                            f.write_str(" |")
                        },
                        f,
                    )?;
                } else {
                    lineno_color.paint_with(
                        &mut |f| {
                            match lineno {
                                Some(n) => write!(f, "{:>width$}", n, width = lineno_width),
                                None => format_repeat_char(' ', lineno_width, f),
                            }?;
                            f.write_str(" |")
                        },
                        f,
                    )?;
                }
                if *line != DisplaySourceLine::Empty {
                    if !inline_marks.is_empty() || 0 < inline_marks_width {
                        f.write_char(' ')?;
                        self.format_inline_marks(inline_marks, inline_marks_width, f)?;
                    }
                    self.format_source_line(line, label_continues, f)?;
                } else if !inline_marks.is_empty() {
                    f.write_char(' ')?;
                    self.format_inline_marks(inline_marks, inline_marks_width, f)?;
                }
                Ok(())
            }
            DisplayLine::Fold { inline_marks } => {
                f.write_str("...")?;
                if !inline_marks.is_empty() || 0 < inline_marks_width {
                    format_repeat_char(' ', lineno_width, f)?;
                    self.format_inline_marks(inline_marks, inline_marks_width, f)?;
                }
                Ok(())
            }
            DisplayLine::Raw(line) => self.format_raw_line(line, lineno_width, label_continues, f),
        }
    }

    fn format_inline_marks(
        &self,
        inline_marks: &[DisplayMark],
        inline_marks_width: usize,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        format_repeat_char(
            ' ',
            inline_marks_width.saturating_sub(inline_marks.len()),
            f,
        )?;
        for mark in inline_marks {
            match (&mark.mark_type, &mark.annotation_type) {
                (DisplayMarkType::AnnotationThrough, DisplayAnnotationType::None) => {
                    f.write_char(' ')?
                }
                (DisplayMarkType::AnnotationThrough, _) => {
                    self.get_annotation_style(&mark.annotation_type)
                        .paint_with(&mut |f| f.write_char('|'), f)?;
                }
                (DisplayMarkType::AnnotationStart, _) => {
                    self.get_annotation_style(&mark.annotation_type)
                        .paint_with(&mut |f| f.write_char('/'), f)?;
                }
            }
        }
        Ok(())
    }
}

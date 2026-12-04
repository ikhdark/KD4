use annotate_snippets::{
    display_list::{
        DisplayAnnotationType, DisplayLine, DisplayList, DisplayMark, DisplayMarkType,
        DisplaySourceLine, FormatOptions, Margin,
    },
    snippet::{Annotation, AnnotationType, Slice, Snippet, SourceAnnotation},
};

fn list<'a>(
    source: &'a str,
    line_start: usize,
    spans: &[(usize, usize, AnnotationType, &'a str)],
    fold: bool,
    margin: Option<Margin>,
) -> DisplayList<'a> {
    DisplayList::from(Snippet {
        slices: vec![Slice {
            source,
            line_start,
            origin: Some("f"),
            fold,
            annotations: spans
                .iter()
                .map(|&(start, end, annotation_type, label)| SourceAnnotation {
                    range: (start, end),
                    label,
                    annotation_type,
                })
                .collect(),
        }],
        opt: FormatOptions {
            margin,
            ..Default::default()
        },
        ..Default::default()
    })
}

fn source_line<'a>(rendered: &'a str, label: &str) -> &'a str {
    rendered
        .lines()
        .find(|row| row.contains(label))
        .unwrap_or_else(|| panic!("missing {:?} in {:?}", label, rendered))
}

#[test]
fn margin_keeps_short_context_and_wide_text() {
    let source = format!("{}x\nx\n\nz", " ".repeat(30));
    let margin = Margin::new(0, 30, 31, 31, 20, 31);
    let rendered = list(
        &source,
        10,
        &[(30, 31, AnnotationType::Error, "x")],
        false,
        Some(margin),
    )
    .to_string();
    assert!(rendered.contains("11 | x\n12 | \n13 | z"), "{}", rendered);
    let margin = Margin::new(0, 0, 0, 0, 80, 8);
    assert!(list("界界界界", 10, &[], false, Some(margin))
        .to_string()
        .contains("10 | 界界界界"));
}

#[test]
fn wide_boundary_and_caret_snap_to_the_same_viewport() {
    let margin = Margin::new(0, 14, 17, 17, 8, 17);
    let rendered = list(
        "0123456789界界abc",
        10,
        &[(12, 13, AnnotationType::Error, "marker")],
        false,
        Some(margin),
    )
    .to_string();
    assert!(
        rendered.contains("10 | ...界abc\n   |      ^ marker"),
        "{}",
        rendered
    );
}

#[test]
fn clipped_multiline_start_and_end_use_source_columns() {
    let source = format!("{}abc\n{}def", " ".repeat(40), " ".repeat(40));
    let margin = Margin::new(40, 40, 43, 43, 30, 43);
    let rendered = list(
        &source,
        10,
        &[(40, 86, AnnotationType::Error, "span")],
        false,
        Some(margin),
    )
    .to_string();
    let rows: Vec<_> = rendered.lines().collect();
    assert_eq!(rows[2].find('a'), rows[3].find('^'), "{}", rendered);
    assert_eq!(rows[4].find('e'), rows[5].find('^'), "{}", rendered);
}

#[test]
fn folded_content_start_preserves_marker_origin_and_coverage() {
    let source = "a\nb\nc\nd\ne\nf";
    let rendered = list(
        source,
        10,
        &[(0, 11, AnnotationType::Error, "span")],
        true,
        None,
    )
    .to_string();
    assert!(rendered.contains("f:10:1\n   |\n10 | / a"), "{}", rendered);
    assert_eq!(source_line(&rendered, "...").matches('|').count(), 1);
    assert!(rendered.contains("^ span"), "{}", rendered);
}

#[test]
fn inline_start_does_not_target_a_previously_appended_annotation_row() {
    let a = (1, 2, AnnotationType::Error, "one");
    let b = (0, 5, AnnotationType::Error, "two");
    for spans in [[a, b], [b, a]] {
        let rendered = list("ab\ncd", 10, &spans, false, None).to_string();
        assert_eq!(source_line(&rendered, "ab"), "10 | / ab");
        assert_eq!(source_line(&rendered, "one"), "   | |  ^ one");
    }
}

#[test]
fn overlapping_spans_keep_lanes_across_annotation_rows_and_continuations() {
    let rendered = list(
        "abc\ndef\nghi\njkl",
        10,
        &[
            (0, 15, AnnotationType::Error, "outer"),
            (4, 10, AnnotationType::Warning, "inner\ncontinued"),
            (9, 10, AnnotationType::Info, "point"),
        ],
        false,
        None,
    )
    .to_string();
    for (row, marks) in [
        ("abc", " /"),
        ("def", "/|"),
        ("ghi", "||"),
        ("inner", "||"),
        ("continued", " |"),
        ("point", " |"),
        ("jkl", " |"),
        ("outer", " |"),
    ] {
        assert_eq!(&source_line(&rendered, row)[5..7], marks, "{}", rendered);
    }
}

#[test]
fn terminator_and_eof_annotations_never_drop_their_label() {
    for (source, range, origin, annotation_row) in [
        ("abc\n", (0, 4), "f:10:1", "   | ^^^^ marked"),
        ("", (0, 0), "f:10:1", "   | ^ marked"),
        ("a\n", (2, 2), "f:11:1", "   | ^ marked"),
        ("a\r\nb", (0, 2), "f:10:1", "   | ^^ marked"),
        ("a\r\nb", (2, 3), "f:10:2", "   |  ^ marked"),
        ("a\nb", (0, 2), "f:10:1", "   | ^^ marked"),
    ] {
        let rendered = list(
            source,
            10,
            &[(range.0, range.1, AnnotationType::Error, "marked")],
            false,
            None,
        )
        .to_string();
        assert!(rendered.contains(origin), "{}", rendered);
        assert_eq!(source_line(&rendered, "marked"), annotation_row);
    }

    let rendered = list(
        "a\r\nb",
        10,
        &[(2, 4, AnnotationType::Error, "marked")],
        false,
        None,
    )
    .to_string();
    assert!(rendered.contains("f:10:2"), "{}", rendered);
    assert!(
        rendered.contains("   |  __^\n11 | | b\n   | |_^ marked"),
        "{}",
        rendered
    );

    let rendered = list(
        "a\nb\nc",
        10,
        &[(0, 4, AnnotationType::Error, "marked")],
        false,
        None,
    )
    .to_string();
    assert!(
        rendered.contains("11 | | b\n   | |__^ marked\n12 |   c"),
        "{}",
        rendered
    );
}

#[test]
fn empty_and_zero_width_spans_have_visible_anchors() {
    for (source, start, end) in [("abc", 1, 1), ("a\u{301}", 1, 2)] {
        let rendered = list(
            source,
            10,
            &[(start, end, AnnotationType::Error, "")],
            false,
            None,
        )
        .to_string();
        assert!(rendered.contains("   |  ^\n"), "{}", rendered);
    }
}

#[test]
fn tabs_are_expanded_at_four_column_stops() {
    let rendered = list(
        "\tx\na界\tx\naa\tx\n   \tx",
        10,
        &[
            (1, 2, AnnotationType::Error, "one"),
            (6, 7, AnnotationType::Error, "two"),
            (11, 12, AnnotationType::Error, "three"),
            (17, 18, AnnotationType::Error, "four"),
        ],
        false,
        None,
    )
    .to_string();
    assert!(!rendered.contains('\t'), "{}", rendered);
    assert!(rendered.contains("10 |     x\n   |     ^ one\n11 | a界 x\n   |     ^ two\n12 | aa  x\n   |     ^ three\n13 |     x\n   |     ^ four"), "{}", rendered);

    let rendered = list(
        "a\tx",
        10,
        &[(1, 2, AnnotationType::Error, "tab")],
        false,
        None,
    )
    .to_string();
    assert!(
        rendered.contains("10 | a   x\n   |  ^^^ tab"),
        "{}",
        rendered
    );
}

#[test]
fn multiline_title_footer_and_source_labels_keep_alignment_and_metadata() {
    let snippet = Snippet {
        title: Some(Annotation {
            annotation_type: AnnotationType::Error,
            id: Some("界"),
            label: Some("head\r\ncontinuation"),
        }),
        footer: vec![
            Annotation {
                annotation_type: AnnotationType::Warning,
                id: Some("界"),
                label: Some("tail\ntail continuation"),
            },
            Annotation {
                annotation_type: AnnotationType::Error,
                id: Some("E1"),
                label: None,
            },
            Annotation {
                annotation_type: AnnotationType::Note,
                id: None,
                label: Some(""),
            },
        ],
        slices: vec![Slice {
            source: "ab",
            line_start: 10,
            origin: None,
            fold: false,
            annotations: vec![
                SourceAnnotation {
                    range: (0, 1),
                    label: "first\nsecond",
                    annotation_type: AnnotationType::Error,
                },
                SourceAnnotation {
                    range: (1, 2),
                    label: "info\ninfo continuation",
                    annotation_type: AnnotationType::Info,
                },
            ],
        }],
        ..Default::default()
    };
    assert_eq!(
        DisplayList::from(snippet).to_string(),
        "error[界]: head\n           continuation\n   |\n10 | ab\n   | ^ first\n   |   second\n   |  - info: info\n   |          info continuation\n   |\n   = warning[界]: tail\n                  tail continuation\n   = error[E1]\n   = note"
    );
}

#[test]
fn fold_only_marks_set_the_gutter_width() {
    let list = DisplayList::from(vec![DisplayLine::Fold {
        inline_marks: vec![DisplayMark {
            mark_type: DisplayMarkType::AnnotationThrough,
            annotation_type: DisplayAnnotationType::Error,
        }],
    }]);
    assert_eq!(list.to_string(), "...|");
}

#[test]
fn zero_anonymized_and_max_line_numbers_align_the_gutter() {
    let list = list("x", 0, &[], false, None);
    assert_eq!(list.to_string(), " --> f\n  |\n0 | x\n  |");
    let mut list = list;
    list.anonymized_line_numbers = true;
    assert_eq!(list.to_string(), "  --> f\n   |\nLL | x\n   |");
}

#[test]
fn last_representable_line_number_needs_no_increment() {
    let rendered = list("x", usize::MAX, &[], false, None).to_string();
    assert!(rendered.contains(&format!("{} | x", usize::MAX)));
    let position = rendered.lines().nth(1).unwrap().find('|').unwrap();
    assert_eq!(position, usize::MAX.to_string().len() + 1);

    #[cfg(target_pointer_width = "64")]
    {
        let rendered = list("x", 999_999_999_999_999_999, &[], false, None).to_string();
        assert_eq!(rendered.lines().nth(1).unwrap().find('|'), Some(19));
    }
}

#[test]
#[should_panic(expected = "Slice line number exceeds usize")]
fn later_unrepresentable_line_number_has_a_deterministic_error() {
    let _ = list("x\ny", usize::MAX, &[], false, None);
}

#[test]
#[should_panic(expected = "must satisfy start <= end <= source length")]
fn out_of_bounds_start_is_not_silently_ignored() {
    let _ = list(
        "x",
        10,
        &[(100, 0, AnnotationType::Error, "bad")],
        false,
        None,
    );
}

#[test]
#[should_panic(expected = "must satisfy start <= end <= source length")]
fn reversed_in_bounds_range_fails_at_conversion() {
    let _ = list(
        "x",
        10,
        &[(1, 0, AnnotationType::Error, "bad")],
        false,
        None,
    );
}

#[test]
fn invalid_or_extreme_margin_coordinates_stay_ordered() {
    for margin in [
        Margin::new(0, 0, usize::MAX, usize::MAX, 80, 10),
        Margin::new(0, 0, 0, usize::MAX, 80, 10),
        Margin::new(30, 30, 31, 0, 10, 31),
        Margin::new(
            usize::MAX - 100,
            usize::MAX - 100,
            usize::MAX - 90,
            usize::MAX - 90,
            110,
            usize::MAX,
        ),
    ] {
        assert!(list("abc", 10, &[], false, Some(margin))
            .to_string()
            .contains("10 | abc"));
    }
}

#[test]
fn clipped_away_anchors_render_the_label_without_a_false_caret() {
    let source = format!("left{}right", " ".repeat(40));
    let margin = Margin::new(0, 43, 49, 49, 20, 49);
    let rendered = list(
        &source,
        10,
        &[
            (0, 4, AnnotationType::Error, "hidden"),
            (44, 49, AnnotationType::Error, "visible"),
        ],
        false,
        Some(margin),
    )
    .to_string();
    assert!(
        !source_line(&rendered, "hidden").contains('^'),
        "{}",
        rendered
    );
    assert!(
        source_line(&rendered, "visible").contains("^^^^^"),
        "{}",
        rendered
    );
}

#[test]
fn late_dense_and_per_line_annotations_remain_in_caller_order() {
    let source = format!("{}{}", "row\n".repeat(256), "x".repeat(1024));
    let mut spans = vec![(2046, 2048, AnnotationType::Error, "first")];
    spans.extend(
        (0..256)
            .rev()
            .map(|i| (i * 4, i * 4 + 1, AnnotationType::Note, "each")),
    );
    spans.push((2040, 2047, AnnotationType::Warning, "last"));
    let list = list(&source, 100, &spans, true, None);
    let rendered = list.to_string();
    assert_eq!(rendered.matches("note: each").count(), 256);
    assert!(rendered.find("first").unwrap() < rendered.find("last").unwrap());

    let content_rows = list
        .body
        .iter()
        .filter(|row| {
            matches!(
                row,
                DisplayLine::Source {
                    line: DisplaySourceLine::Content { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(content_rows, 257);
}

#[test]
fn a_blank_first_label_row_still_introduces_a_prefixed_continuation() {
    let snippet = Snippet {
        title: Some(Annotation {
            id: Some("E1"),
            label: Some("\nmessage"),
            annotation_type: AnnotationType::Error,
        }),
        ..Snippet::default()
    };
    assert_eq!(
        DisplayList::from(snippet).to_string(),
        "error[E1]: \n           message"
    );
}

#[test]
fn a_custom_stylesheet_still_receives_legacy_paint_callbacks() {
    use annotate_snippets::formatter::style::{Style, StyleClass, Stylesheet};
    use std::{cell::Cell, fmt, rc::Rc};

    struct RecordingStyle(Rc<Cell<usize>>);
    impl Style for RecordingStyle {
        fn paint(&self, text: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(text)
        }

        fn paint_fn<'a>(
            &self,
            callback: Box<dyn FnOnce(&mut fmt::Formatter<'_>) -> fmt::Result + 'a>,
            f: &mut fmt::Formatter<'_>,
        ) -> fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("<")?;
            callback(f)?;
            f.write_str(">")
        }

        fn bold(&self) -> Box<dyn Style> {
            Box::new(RecordingStyle(Rc::clone(&self.0)))
        }
    }

    struct RecordingStylesheet(Rc<Cell<usize>>);
    impl Stylesheet for RecordingStylesheet {
        fn get_style(&self, _class: StyleClass) -> Box<dyn Style> {
            Box::new(RecordingStyle(Rc::clone(&self.0)))
        }
    }

    let mut list = list(
        "a\nb",
        10,
        &[(0, 3, AnnotationType::Error, "span")],
        false,
        None,
    );
    let paint_count = Rc::new(Cell::new(0));
    list.stylesheet = Box::new(RecordingStylesheet(Rc::clone(&paint_count)));
    let rendered = list.to_string();
    assert!(rendered.contains("<10 |> </> a"), "{}", rendered);
    assert!(rendered.contains("<11 |> <|> b"), "{}", rendered);
    assert!(paint_count.get() > 5);
}

#[cfg(feature = "color")]
#[test]
fn ansi_bold_and_colored_snippet_keep_the_layout() {
    use annotate_snippets::formatter::style::{StyleClass, Stylesheet};
    use annotate_snippets::stylesheets::color::AnsiTermStylesheet;
    use std::fmt::{self, Display};

    struct Bold;
    impl Display for Bold {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            AnsiTermStylesheet
                .get_style(StyleClass::None)
                .bold()
                .paint("bold", f)
        }
    }
    assert_eq!(Bold.to_string(), "\x1b[1mbold\x1b[0m");

    let mut list = list(
        "abc\ndef",
        10,
        &[(0, 7, AnnotationType::Error, "first\ncontinued")],
        false,
        None,
    );
    let plain = list.to_string();
    list.stylesheet = Box::new(AnsiTermStylesheet);
    let color = list.to_string();
    assert!(color.contains("\x1b["));
    let mut stripped = String::new();
    let mut remaining = color.as_str();
    while let Some((before, escape)) = remaining.split_once("\x1b[") {
        stripped.push_str(before);
        remaining = escape.split_once('m').unwrap().1;
    }
    stripped.push_str(remaining);
    assert_eq!(stripped, plain);
}

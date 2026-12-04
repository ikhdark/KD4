use std::fmt::{self, Display};

use yansi_term::{Color, Color::Fixed, Style as AnsiTermStyle};

use crate::formatter::style::{Style, StyleClass, Stylesheet};

struct AnsiTermStyleWrapper {
    style: AnsiTermStyle,
}

impl Style for AnsiTermStyleWrapper {
    fn paint(&self, text: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.style.paint(text).fmt(f)
    }

    fn paint_fn<'a>(
        &self,
        c: Box<dyn FnOnce(&mut fmt::Formatter<'_>) -> fmt::Result + 'a>,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        self.style.paint_fn(c).fmt(f)
    }

    fn paint_with(
        &self,
        c: &mut dyn FnMut(&mut fmt::Formatter<'_>) -> fmt::Result,
        f: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        self.style.paint_fn(c).fmt(f)
    }

    fn bold(&self) -> Box<dyn Style> {
        Box::new(AnsiTermStyleWrapper {
            style: self.style.bold(),
        })
    }
}

pub struct AnsiTermStylesheet;

impl AnsiTermStylesheet {
    const fn style(foreground: Option<Color>, is_bold: bool) -> AnsiTermStyleWrapper {
        AnsiTermStyleWrapper {
            style: AnsiTermStyle {
                foreground,
                background: None,
                is_bold,
                is_dimmed: false,
                is_italic: false,
                is_underline: false,
                is_blink: false,
                is_reverse: false,
                is_hidden: false,
                is_strikethrough: false,
            },
        }
    }

    fn style_for(class: StyleClass) -> &'static AnsiTermStyleWrapper {
        static ERROR: AnsiTermStyleWrapper = AnsiTermStylesheet::style(Some(Fixed(9)), true);
        static WARNING: AnsiTermStyleWrapper = AnsiTermStylesheet::style(Some(Fixed(11)), true);
        static INFO: AnsiTermStyleWrapper = AnsiTermStylesheet::style(Some(Fixed(12)), true);
        static HELP: AnsiTermStyleWrapper = AnsiTermStylesheet::style(Some(Fixed(14)), true);
        static BOLD: AnsiTermStyleWrapper = AnsiTermStylesheet::style(None, true);
        static PLAIN: AnsiTermStyleWrapper = AnsiTermStylesheet::style(None, false);

        match class {
            StyleClass::Error => &ERROR,
            StyleClass::Warning => &WARNING,
            StyleClass::Info | StyleClass::LineNo => &INFO,
            StyleClass::Note | StyleClass::Emphasis => &BOLD,
            StyleClass::Help => &HELP,
            StyleClass::None => &PLAIN,
        }
    }
}

impl Stylesheet for AnsiTermStylesheet {
    fn get_style(&self, class: StyleClass) -> Box<dyn Style> {
        Box::new(AnsiTermStyleWrapper {
            style: Self::style_for(class).style,
        })
    }

    fn borrowed_style(&self, class: StyleClass) -> Option<&dyn Style> {
        Some(Self::style_for(class))
    }
}

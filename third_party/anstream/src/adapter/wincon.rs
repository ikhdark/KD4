use anstyle_parse::state::{state_change, Action, State};

/// Incrementally convert to wincon calls for non-contiguous data
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct WinconBytes {
    parser: anstyle_parse::Parser,
    state: State,
    capture: WinconCapture,
}

impl WinconBytes {
    /// Initial state
    pub fn new() -> Self {
        Default::default()
    }

    /// Strip the next segment of data
    ///
    /// Exhaust the iterator to advance the parser through the entire segment.
    pub fn extract_next<'s>(&'s mut self, bytes: &'s [u8]) -> WinconBytesIter<'s> {
        WinconBytesIter {
            bytes,
            parser: self,
        }
    }

    #[cfg(all(windows, feature = "wincon"))]
    pub(crate) fn is_ground(&self) -> bool {
        self.state == State::Ground
    }

    pub(crate) fn style(&self) -> anstyle::Style {
        self.capture.style
    }

    pub(crate) fn advance(&mut self, byte: u8) -> Option<char> {
        // Only bypass OscPut, which cannot advance the dependency's state.
        // Preserve OSC entry, terminators and aborts, but never accumulate its
        // payload: there is no OSC consumer in this adapter.
        if self.state == State::Utf8 {
            self.parser.advance(&mut self.capture, byte);
            if self.capture.printable.is_some() {
                self.state = State::Ground;
            }
        } else {
            let (next, action) = state_change(self.state, byte);
            if action == Action::OscPut {
                return None;
            }
            if next != State::Anywhere {
                self.state = next;
            }
            self.parser.advance(&mut self.capture, byte);
        }
        self.capture.printable.take()
    }
}

/// See [`WinconBytes`]
#[derive(Debug, PartialEq, Eq)]
pub struct WinconBytesIter<'s> {
    bytes: &'s [u8],
    parser: &'s mut WinconBytes,
}

impl Iterator for WinconBytesIter<'_> {
    type Item = (anstyle::Style, String);

    fn next(&mut self) -> Option<Self::Item> {
        let mut printable = String::new();
        let mut style = self.parser.style();
        while let Some((&byte, rest)) = self.bytes.split_first() {
            self.bytes = rest;
            if let Some(c) = self.parser.advance(byte) {
                printable.push(c);
            }
            let next = self.parser.style();
            if next != style {
                if !printable.is_empty() {
                    break;
                }
                style = next;
            }
        }
        if printable.is_empty() {
            None
        } else {
            Some((style, printable))
        }
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct WinconCapture {
    style: anstyle::Style,
    printable: Option<char>,
}

impl anstyle_parse::Perform for WinconCapture {
    fn print(&mut self, c: char) {
        self.printable = Some(c);
    }

    fn execute(&mut self, byte: u8) {
        if byte.is_ascii_whitespace() {
            self.printable = Some(byte as char);
        }
    }

    fn csi_dispatch(
        &mut self,
        params: &anstyle_parse::Params,
        intermediates: &[u8],
        ignore: bool,
        action: u8,
    ) {
        if ignore || action != b'm' || !intermediates.is_empty() {
            return;
        }

        use anstyle::Effects as E;
        let mut style = self.style;
        let mut params = params.iter().peekable();
        while let Some(group) = params.next() {
            let (code, subparams) = match group.split_first() {
                Some((&code, subparams)) => (code, subparams),
                None => continue,
            };
            style = match code {
                0 => anstyle::Style::default(),
                1 => style.bold(),
                2 => style.dimmed(),
                3 => style.italic(),
                4 => match subparams {
                    [] | [1] => underline(style, E::UNDERLINE),
                    [0] => underline(style, E::new()),
                    [2] => underline(style, E::DOUBLE_UNDERLINE),
                    [3] => underline(style, E::CURLY_UNDERLINE),
                    [4] => underline(style, E::DOTTED_UNDERLINE),
                    [5] => underline(style, E::DASHED_UNDERLINE),
                    _ => style,
                },
                7 => style.invert(),
                8 => style.hidden(),
                9 => style.strikethrough(),
                21 => underline(style, E::DOUBLE_UNDERLINE),
                22 => remove(style, E::BOLD | E::DIMMED),
                23 => remove(style, E::ITALIC),
                24 => underline(style, E::new()),
                27 => remove(style, E::INVERT),
                28 => remove(style, E::HIDDEN),
                29 => remove(style, E::STRIKETHROUGH),
                30..=37 => style.fg_color(Some(ansi_color(code - 30, false))),
                39 => style.fg_color(None),
                40..=47 => style.bg_color(Some(ansi_color(code - 40, false))),
                49 => style.bg_color(None),
                59 => style.underline_color(None),
                90..=97 => style.fg_color(Some(ansi_color(code - 90, true))),
                100..=107 => style.bg_color(Some(ansi_color(code - 100, true))),
                38 | 48 | 58 => {
                    let color = if subparams.is_empty() {
                        // Semicolon color syntax consumes separate top-level
                        // groups, but stops as soon as its fixed arity is met.
                        let mut component = || match params.peek() {
                            Some([_]) => params.next().map(|param| param[0]),
                            _ => None,
                        };
                        match component() {
                            Some(5) => component().and_then(indexed),
                            Some(2) => match (component(), component(), component()) {
                                (Some(r), Some(g), Some(b)) => rgb(r, g, b),
                                _ => None,
                            },
                            _ => None,
                        }
                    } else {
                        match *subparams {
                            [5, n] => indexed(n),
                            [2, r, g, b] | [2, _, r, g, b, ..] => rgb(r, g, b),
                            _ => None,
                        }
                    };
                    match (code, color) {
                        (38, Some(color)) => style.fg_color(Some(color)),
                        (48, Some(color)) => style.bg_color(Some(color)),
                        (58, Some(color)) => style.underline_color(Some(color)),
                        _ => style,
                    }
                }
                _ => style,
            };
        }
        self.style = style;
    }
}

fn remove(style: anstyle::Style, effects: anstyle::Effects) -> anstyle::Style {
    style.effects(style.get_effects().remove(effects))
}

fn underline(style: anstyle::Style, effect: anstyle::Effects) -> anstyle::Style {
    use anstyle::Effects as E;
    let mask = E::UNDERLINE
        | E::DOUBLE_UNDERLINE
        | E::CURLY_UNDERLINE
        | E::DOTTED_UNDERLINE
        | E::DASHED_UNDERLINE;
    remove(style, mask) | effect
}

fn indexed(value: u16) -> Option<anstyle::Color> {
    Some(anstyle::Ansi256Color(u8::try_from(value).ok()?).into())
}

fn rgb(r: u16, g: u16, b: u16) -> Option<anstyle::Color> {
    Some(
        anstyle::RgbColor(
            u8::try_from(r).ok()?,
            u8::try_from(g).ok()?,
            u8::try_from(b).ok()?,
        )
        .into(),
    )
}

fn ansi_color(digit: u16, bright: bool) -> anstyle::Color {
    use anstyle::AnsiColor as C;
    [
        C::Black,
        C::Red,
        C::Green,
        C::Yellow,
        C::Blue,
        C::Magenta,
        C::Cyan,
        C::White,
    ][usize::from(digit)]
    .bright(bright)
    .into()
}

#[cfg(test)]
mod test {
    use super::*;
    use proptest::prelude::*;

    #[track_caller]
    fn verify(input: &str, expected: Vec<(anstyle::Style, &str)>) {
        let expected = expected
            .into_iter()
            .map(|(style, value)| (style, value.to_owned()))
            .collect::<Vec<_>>();
        let mut state = WinconBytes::new();
        let actual = state.extract_next(input.as_bytes()).collect::<Vec<_>>();
        assert_eq!(expected, actual, "{input:?}");
    }

    #[test]
    fn start() {
        let green_on_red = anstyle::AnsiColor::Green.on(anstyle::AnsiColor::Red);
        let input = format!("{green_on_red}Hello{green_on_red:#} world!");
        let expected = vec![
            (green_on_red, "Hello"),
            (anstyle::Style::default(), " world!"),
        ];
        verify(&input, expected);
    }

    #[test]
    fn middle() {
        let green_on_red = anstyle::AnsiColor::Green.on(anstyle::AnsiColor::Red);
        let input = format!("Hello {green_on_red}world{green_on_red:#}!");
        let expected = vec![
            (anstyle::Style::default(), "Hello "),
            (green_on_red, "world"),
            (anstyle::Style::default(), "!"),
        ];
        verify(&input, expected);
    }

    #[test]
    fn end() {
        let green_on_red = anstyle::AnsiColor::Green.on(anstyle::AnsiColor::Red);
        let input = format!("Hello {green_on_red}world!{green_on_red:#}");
        let expected = vec![
            (anstyle::Style::default(), "Hello "),
            (green_on_red, "world!"),
        ];
        verify(&input, expected);
    }

    #[test]
    fn ansi256_colors() {
        let ansi_11 = anstyle::Ansi256Color(11).on_default();
        // termcolor only supports "brights" via these
        let input = format!("Hello {ansi_11}world{ansi_11:#}!");
        let expected = vec![
            (anstyle::Style::default(), "Hello "),
            (ansi_11, "world"),
            (anstyle::Style::default(), "!"),
        ];
        verify(&input, expected);
    }

    #[test]
    fn grouped_colors_and_selective_resets() {
        use anstyle::{Ansi256Color, AnsiColor, Effects, RgbColor, Style};
        verify(
            "\x1b[38;5;1;44mA\x1b[38;2;10;20;30;39mB\x1b[48:2::11:22:33;58:2:0:44:55:66;1;2;3;4:3;7;8;9mC\
             \x1b[22;23;24;27;28;29;59mD\x1b[49mE",
            vec![
                (Style::new().fg_color(Some(Ansi256Color(1).into())).bg_color(Some(AnsiColor::Blue.into())), "A"),
                (Style::new().bg_color(Some(AnsiColor::Blue.into())), "B"),
                (Style::new().bg_color(Some(RgbColor(11, 22, 33).into()))
                    .underline_color(Some(RgbColor(44, 55, 66).into()))
                    .bold().dimmed().italic().invert().hidden().strikethrough()
                    | Effects::CURLY_UNDERLINE, "C"),
                (Style::new().bg_color(Some(RgbColor(11, 22, 33).into())), "D"),
                (Style::new(), "E"),
            ],
        );
        verify(
            "\x1b[4;31mA\x1b[4;2mB\x1b[4:3mC\x1b[4:2mD\x1b[4mE\x1b[4:0mF",
            {
                let red = AnsiColor::Red.on_default();
                vec![
                    (red.underline(), "A"),
                    (red.underline().dimmed(), "B"),
                    (red.dimmed() | Effects::CURLY_UNDERLINE, "C"),
                    (red.dimmed() | Effects::DOUBLE_UNDERLINE, "D"),
                    (red.dimmed().underline(), "E"),
                    (red.dimmed(), "F"),
                ]
            },
        );
    }

    #[test]
    fn selective_resets_leave_unrelated_effects_in_place() {
        use anstyle::{Ansi256Color, AnsiColor, Effects, Style};
        let red = AnsiColor::Red.on_default();
        for (set, reset, effect) in [
            ("1;2", "22", Effects::BOLD | Effects::DIMMED),
            ("3", "23", Effects::ITALIC),
            ("4:4", "24", Effects::DOTTED_UNDERLINE),
            ("7", "27", Effects::INVERT),
            ("8", "28", Effects::HIDDEN),
            ("9", "29", Effects::STRIKETHROUGH),
        ] {
            let preserved = if effect == Effects::INVERT {
                red.italic()
            } else {
                red.invert()
            };
            let other = if effect == Effects::INVERT { 3 } else { 7 };
            verify(
                &format!("\x1b[31;{other};{set}mA\x1b[{reset}mB"),
                vec![(preserved | effect, "A"), (preserved, "B")],
            );
        }
        verify(
            "\x1b[31;58;5;2;1mA\x1b[59mB",
            vec![
                (
                    red.bold().underline_color(Some(Ansi256Color(2).into())),
                    "A",
                ),
                (red.bold(), "B"),
            ],
        );
        verify(
            "\x1b[38:2:11:22:33;48;5;4mX",
            vec![(
                Style::new()
                    .fg_color(Some(anstyle::RgbColor(11, 22, 33).into()))
                    .bg_color(Some(Ansi256Color(4).into())),
                "X",
            )],
        );
    }

    #[test]
    fn unrelated_csi_and_incremental_osc_do_not_change_style() {
        let red = anstyle::AnsiColor::Red.on_default();
        verify("\x1b[31mA\x1b[>0mB\x1b[0 mC", vec![(red, "ABC")]);
        let mut parser = WinconBytes::new();
        assert_eq!(parser.extract_next(b"\x1b[31m\x1b]0;").count(), 0);
        for _ in 0..256 {
            assert_eq!(parser.extract_next(&[b'x'; 4096]).count(), 0);
        }
        let mut result = parser.extract_next("\x07ö".as_bytes());
        assert_eq!(result.next(), Some((red, "ö".to_owned())));
        assert_eq!(result.next(), None);
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore)]  // See https://github.com/AltSysrq/proptest/issues/253
        fn wincon_no_escapes(s in "\\PC*") {
            let expected = if s.is_empty() {
                vec![]
            } else {
                vec![(anstyle::Style::default(), s.clone())]
            };
            let mut state = WinconBytes::new();
            let actual = state.extract_next(s.as_bytes()).collect::<Vec<_>>();
            assert_eq!(expected, actual);
        }
    }
}

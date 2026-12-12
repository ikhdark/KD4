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

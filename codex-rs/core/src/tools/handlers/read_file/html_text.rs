use std::borrow::Cow;
use std::ops::Range;

/// Elements whose contents are not document text.
const SKIPPED: [&str; 9] = [
    "canvas", "head", "iframe", "noscript", "object", "script", "style", "svg", "template",
];
/// Elements set apart by a blank line.
const PARAGRAPHS: [&str; 19] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "dl",
    "fieldset",
    "figure",
    "footer",
    "form",
    "header",
    "hr",
    "main",
    "nav",
    "ol",
    "p",
    "section",
    "table",
    "ul",
];
/// Elements on lines of their own.
const LINES: [&str; 13] = [
    "body",
    "caption",
    "dd",
    "div",
    "dt",
    "figcaption",
    "html",
    "legend",
    "summary",
    "tbody",
    "tfoot",
    "thead",
    "tr",
];
const HEADINGS: [&str; 6] = ["# ", "## ", "### ", "#### ", "##### ", "###### "];

pub(super) fn render(html: &str) -> String {
    // ASCII lowercasing keeps byte offsets, so one index serves both.
    let lower = html.to_ascii_lowercase();
    let mut out = Output::default();
    let mut preformatted = 0usize;
    // The open link's target and where its text starts.
    let mut link = None::<(String, usize)>;
    let mut position = 0;
    while let Some(offset) = html[position..].find('<') {
        let start = position + offset;
        out.text(&decode(&html[position..start]), preformatted > 0);
        position = start;
        if lower[start..].starts_with("<!--") {
            match lower[start + 4..].find("-->") {
                Some(end) => position = start + 4 + end + 3,
                None => return out.finish(),
            }
            continue;
        }
        let (name, closing, self_closing, attributes) = match markup(&lower, start) {
            Markup::Literal => {
                out.text("<", preformatted > 0);
                position = start + 1;
                continue;
            }
            Markup::Unterminated => break,
            Markup::Tag {
                name,
                closing,
                self_closing,
                attributes,
                end,
            } => {
                position = end;
                (name, closing, self_closing, attributes)
            }
        };
        let heading = match name.as_bytes() {
            [b'h', level @ b'1'..=b'6'] => Some(HEADINGS[usize::from(level - b'1')]),
            _ => None,
        };
        match name {
            _ if !closing
                && !self_closing
                && SKIPPED.contains(&name) =>
            {
                let end = if is_raw_skipped(name) {
                    closing_tag_end(&lower, position, name)
                } else {
                    skipped_container_end(&lower, position, name)
                };
                match end {
                    Some(end) => position = end,
                    None => return out.finish(),
                }
            }
            "br" => out.line_break(),
            "pre" => {
                out.paragraph();
                if closing {
                    preformatted = preformatted.saturating_sub(1);
                } else if !self_closing {
                    preformatted += 1;
                }
                out.preformatted_start = !closing && !self_closing;
            }
            "li" => {
                out.line();
                out.prefix = if closing { "" } else { "- " };
            }
            "tr" => {
                out.line();
                out.row_cells = 0;
            }
            "td" | "th" if !closing => out.start_cell(),
            "a" if closing => {
                if let Some((target, from)) = link.take()
                    && !out.text[from..].contains(&target)
                {
                    out.space = true;
                    out.word(&format!("[{target}]"));
                }
            }
            "a" => {
                link = link_target(&html[attributes.clone()], &lower[attributes])
                    .map(|target| (target, out.text.len()));
            }
            _ if heading.is_some() => {
                out.paragraph();
                out.prefix = heading.filter(|_| !closing).unwrap_or_default();
            }
            _ if PARAGRAPHS.contains(&name) => out.paragraph(),
            _ if LINES.contains(&name) => out.line(),
            _ => {}
        }
    }
    out.text(&decode(&html[position..]), preformatted > 0);
    out.finish()
}

enum Markup<'a> {
    /// A `<` that starts no tag, as in `a < b`.
    Literal,
    /// A tag without its closing `>`; the rest stays text.
    Unterminated,
    Tag {
        /// Lowercase element name; empty for `<!...>` and `<?...>`.
        name: &'a str,
        closing: bool,
        self_closing: bool,
        attributes: Range<usize>,
        end: usize,
    },
}

fn markup(lower: &str, start: usize) -> Markup<'_> {
    let bytes = lower.as_bytes();
    let closing = bytes.get(start + 1) == Some(&b'/');
    let name_start = start + 1 + usize::from(closing);
    let declaration = !closing && matches!(bytes.get(name_start), Some(b'!' | b'?'));
    if !declaration && !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return Markup::Literal;
    }
    let mut index = name_start + usize::from(declaration);
    while bytes
        .get(index)
        .is_some_and(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'_'))
    {
        index += 1;
    }
    let name = if declaration {
        ""
    } else {
        &lower[name_start..index]
    };
    let attributes = index;
    // A quoted value may contain `>`.
    let mut quote = None;
    let mut value = false;
    while let Some(&byte) = bytes.get(index) {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None => match byte {
                b'>' => {
                    return Markup::Tag {
                        name,
                        closing,
                        self_closing: bytes[..index].ends_with(b"/"),
                        attributes: attributes..index,
                        end: index + 1,
                    };
                }
                b'=' => value = true,
                b'"' | b'\'' if value => {
                    quote = Some(byte);
                    value = false;
                }
                byte if byte.is_ascii_whitespace() => {}
                _ => value = false,
            },
        }
        index += 1;
    }
    Markup::Unterminated
}

fn is_raw_skipped(name: &str) -> bool {
    matches!(name, "script" | "style" | "iframe")
}

fn skipped_container_end(lower: &str, mut position: usize, container: &str) -> Option<usize> {
    let mut depth = 1usize;
    while let Some(offset) = lower[position..].find('<') {
        let start = position + offset;
        if lower[start..].starts_with("<!--") {
            position = start + 4 + lower[start + 4..].find("-->")? + 3;
            continue;
        }
        match markup(lower, start) {
            Markup::Literal => position = start + 1,
            Markup::Unterminated => return None,
            Markup::Tag { name, closing, self_closing, end, .. } => {
                position = end;
                if name == container {
                    if closing {
                        depth -= 1;
                        if depth == 0 {
                            return Some(position);
                        }
                    } else if !self_closing {
                        depth += 1;
                    }
                } else if !closing && !self_closing && is_raw_skipped(name) {
                    position = closing_tag_end(lower, position, name)?;
                }
            }
        }
    }
    None
}

/// The end of the first `</name>` at or after `from` in raw text.
fn closing_tag_end(lower: &str, from: usize, name: &str) -> Option<usize> {
    let pattern = format!("</{name}");
    let mut search = from;
    while let Some(offset) = lower[search..].find(&pattern) {
        search += offset + pattern.len();
        if lower[search..]
            .starts_with(|next: char| next == '>' || next == '/' || next.is_ascii_whitespace())
        {
            return lower[search..].find('>').map(|end| search + end + 1);
        }
    }
    None
}

/// A link's `http(s)` target, shortened to `path:lines` for blob line links.
/// Fragment and relative links name nothing beyond the document.
fn link_target(attributes: &str, lower: &str) -> Option<String> {
    let href = decode(attribute(attributes, lower, "href")?.trim()).into_owned();
    let scheme = href.to_ascii_lowercase();
    if !scheme.starts_with("https://") && !scheme.starts_with("http://") {
        return None;
    }
    if let Some((_, blob)) = href.split_once("/blob/")
        && let Some((_, file)) = blob.split_once('/')
        && let Some((path, lines)) = file.split_once("#L")
    {
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        let lines = lines.replacen("-L", "-", 1);
        if !path.is_empty()
            && !lines.is_empty()
            && lines
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
        {
            return Some(format!("{path}:{lines}"));
        }
    }
    Some(href)
}

/// The raw value of attribute `name`.
fn attribute<'a>(attributes: &'a str, lower: &str, name: &str) -> Option<&'a str> {
    let bytes = lower.as_bytes();
    let mut index = 0;
    loop {
        while bytes
            .get(index)
            .is_some_and(|&byte| byte.is_ascii_whitespace() || byte == b'/')
        {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let start = index;
        while bytes
            .get(index)
            .is_some_and(|&byte| !byte.is_ascii_whitespace() && byte != b'=' && byte != b'/')
        {
            index += 1;
        }
        let found = &lower[start..index] == name;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            continue;
        }
        index += 1;
        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
            index += 1;
        }
        let value = match bytes.get(index) {
            Some(&quote @ (b'"' | b'\'')) => {
                let start = index + 1;
                index = lower[start..]
                    .find(char::from(quote))
                    .map_or(bytes.len(), |end| start + end);
                let value = &attributes[start..index];
                index += 1;
                value
            }
            _ => {
                let start = index;
                while bytes
                    .get(index)
                    .is_some_and(|byte| !byte.is_ascii_whitespace())
                {
                    index += 1;
                }
                &attributes[start..index]
            }
        };
        if found {
            return Some(value);
        }
    }
}

/// Decodes character references; unknown or unterminated ones stay literal.
fn decode(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        decoded.push_str(&rest[..index]);
        rest = &rest[index..];
        let reference = rest.as_bytes()[1..]
            .iter()
            .take(33)
            .position(|&byte| byte == b';')
            .and_then(|end| Some((entity(&rest[1..=end])?, end + 2)));
        match reference {
            Some((character, length)) => {
                decoded.push(character);
                rest = &rest[length..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    Cow::Owned(decoded)
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return char::from_u32(code).filter(|character| *character != '\0');
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" | "thinsp" => ' ',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "bull" => '\u{2022}',
        "hellip" => '\u{2026}',
        "middot" => '\u{b7}',
        "laquo" => '\u{ab}',
        "raquo" => '\u{bb}',
        "larr" => '\u{2190}',
        "uarr" => '\u{2191}',
        "rarr" => '\u{2192}',
        "darr" => '\u{2193}',
        "harr" => '\u{2194}',
        "rArr" => '\u{21d2}',
        "times" => '\u{d7}',
        "divide" => '\u{f7}',
        "plusmn" => '\u{b1}',
        "le" => '\u{2264}',
        "ge" => '\u{2265}',
        "ne" => '\u{2260}',
        "deg" => '\u{b0}',
        "sect" => '\u{a7}',
        "para" => '\u{b6}',
        "copy" => '\u{a9}',
        "reg" => '\u{ae}',
        "trade" => '\u{2122}',
        "check" => '\u{2713}',
        _ => return None,
    })
}

#[derive(Default)]
struct Output {
    text: String,
    /// Whitespace separated the last word from the next.
    space: bool,
    /// Number of cells opened in the current row, including blanks.
    row_cells: usize,
    /// A heading or list marker owed to the next word.
    prefix: &'static str,
    /// The next preformatted text directly follows `<pre>`.
    preformatted_start: bool,
}

impl Output {
    fn at_line_start(&self) -> bool {
        self.text.is_empty() || self.text.ends_with('\n')
    }

    fn start_cell(&mut self) {
        if self.row_cells > 0 || !self.at_line_start() {
            self.text.push_str(" | ");
        }
        self.row_cells += 1;
        self.space = false;
    }

    fn word(&mut self, word: &str) {
        if !self.at_line_start() && self.space && !self.text.ends_with(' ') {
            self.text.push(' ');
        }
        self.text.push_str(std::mem::take(&mut self.prefix));
        self.text.push_str(word);
        self.space = false;
    }

    fn line(&mut self) {
        if !self.at_line_start() {
            self.text.push('\n');
        }
        self.space = false;
    }

    fn paragraph(&mut self) {
        self.line();
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.text.push('\n');
        }
    }

    fn line_break(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            self.text.push('\n');
        }
        self.space = false;
    }

    fn text(&mut self, text: &str, preformatted: bool) {
        if text.is_empty() {
            return;
        }
        if preformatted {
            let normalized = text.replace("\r\n", "\n");
            let mut text = normalized.as_str();
            if std::mem::take(&mut self.preformatted_start) {
                text = text.strip_prefix('\n').unwrap_or(text);
            }
            if !text.is_empty() {
                self.word(text);
            }
            return;
        }
        for (index, word) in text.split(char::is_whitespace).enumerate() {
            self.space |= index > 0;
            if !word.is_empty() {
                self.word(word);
            }
        }
    }

    fn finish(mut self) -> String {
        self.text.truncate(self.text.trim_end().len());
        self.text.push('\n');
        self.text
    }
}

//! Reduces a compiler's symbol name to the name the function has in its source.

/// Mangled names nest as deep as the types they mention.
const MAX_DEPTH: u32 = 64;
const CLOSURE: &str = "{closure}";

/// The function's own name; a closure keeps the name of the function around it. Names that
/// cannot be read stay as they are.
pub(super) fn readable(raw: &str) -> String {
    // LLVM puts the file before the name of a function that only its file can see.
    let name = match raw.rsplit_once([':', ';']) {
        Some((file, name))
            if !name.is_empty() && file.contains('.') && !file.contains([':', '<', '(', ' ']) =>
        {
            name
        }
        _ => raw,
    };
    if let Some(mangled) = name.strip_prefix("_R") {
        let mut symbol = RustSymbol {
            rest: mangled,
            depth: 0,
        };
        return symbol
            .path()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| raw.to_owned());
    }
    let itanium = name.strip_prefix("_ZN").or_else(|| name.strip_prefix("_Z"));
    if let Some(found) = itanium.and_then(length_prefixed) {
        return found;
    }
    // Microsoft C++: `?name@scope@@...`, or `??$name@arguments@scope@@...` for a template.
    if let Some(mangled) = name.strip_prefix("??$").or_else(|| name.strip_prefix('?'))
        && let Some((found, _)) = mangled.split_once('@')
        && !found.is_empty()
        && !found.starts_with('?')
    {
        return found.to_owned();
    }
    last_segment(name)
}

/// Legacy Rust and Itanium C++ names: identifiers that each follow their length.
fn length_prefixed(mangled: &str) -> Option<String> {
    let mut rest = mangled.trim_start_matches(['K', 'V', 'r']);
    let mut parts = Vec::new();
    while let Some((part, after)) = sized(rest) {
        parts.push(part);
        rest = after;
    }
    let is_hash = |part: &str| {
        part.len() == 17
            && part.starts_with('h')
            && part[1..].bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if parts.len() > 1 && parts.last().is_some_and(|last| is_hash(last)) {
        parts.pop();
        let mut path = parts.join("::");
        for (escape, text) in [
            ("_$", "$"),
            ("$LT$", "<"),
            ("$GT$", ">"),
            ("$LP$", "("),
            ("$RP$", ")"),
            ("$u7b$", "{"),
            ("$u7d$", "}"),
            ("$u20$", " "),
            ("..", "::"),
        ] {
            path = path.replace(escape, text);
        }
        return Some(last_segment(&path));
    }
    parts.last().map(|last| (*last).to_owned())
}

fn sized(text: &str) -> Option<(&str, &str)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let length = text[..digits].parse().ok()?;
    text[digits..].split_at_checked(length)
}

/// The last part of a readable path such as `<a::B as C>::run::<u8>` or `geo::area(int)`.
fn last_segment(path: &str) -> String {
    let mut segments = Vec::new();
    let mut depth = 0_usize;
    let mut start = 0;
    let bytes = path.as_bytes();
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'<' | b'(' | b'{' | b'[' => depth += 1,
            b'>' if at > 0 && bytes[at - 1] == b'-' => {}
            b'>' | b')' | b'}' | b']' => depth = depth.saturating_sub(1),
            b':' if depth == 0 && at >= start && bytes.get(at + 1) == Some(&b':') => {
                segments.push(&path[start..at]);
                start = at + 2;
            }
            _ => {}
        }
    }
    segments.push(&path[start..]);
    // Generic arguments after `::` and the numbering of closures are not names.
    let in_closure = segments.iter().any(|segment| segment.starts_with('{')) && segments.len() > 1;
    let named = segments
        .iter()
        .rev()
        .find(|segment| !segment.is_empty() && !segment.starts_with(['<', '{']));
    let Some(name) = named else {
        return path.to_owned();
    };
    // A name that starts with a bracket, such as Istanbul's `(anonymous_0)`, is a whole name.
    let end = name
        .find(['<', '('])
        .filter(|end| *end > 0)
        .unwrap_or(name.len());
    let name = name[..end].trim_end();
    if in_closure {
        format!("{name}::{CLOSURE}")
    } else {
        name.to_owned()
    }
}

/// Reads just enough of a Rust v0 symbol to know which identifier names the function.
struct RustSymbol<'a> {
    rest: &'a str,
    depth: u32,
}

impl RustSymbol<'_> {
    fn take(&mut self) -> Option<char> {
        let mut characters = self.rest.chars();
        let first = characters.next()?;
        self.rest = characters.as_str();
        Some(first)
    }

    fn take_if(&mut self, expected: char) -> bool {
        let rest = self.rest.strip_prefix(expected);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    /// Numbers, back references and constant values all end with `_`.
    fn skip_number(&mut self) -> Option<()> {
        self.rest = self.rest.split_once('_')?.1;
        Some(())
    }

    fn identifier(&mut self) -> Option<String> {
        if self.take_if('s') {
            self.skip_number()?;
        }
        self.take_if('u');
        let digits = if self.rest.starts_with('0') {
            1
        } else {
            self.rest.bytes().take_while(u8::is_ascii_digit).count()
        };
        let length: usize = self.rest[..digits].parse().ok()?;
        self.rest = &self.rest[digits..];
        self.take_if('_');
        let (name, rest) = self.rest.split_at_checked(length)?;
        self.rest = rest;
        Some(name.to_owned())
    }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        self.depth += 1;
        let result = if self.depth < MAX_DEPTH {
            read(self)
        } else {
            None
        };
        self.depth -= 1;
        result
    }

    /// The name of the item the path leads to; empty for an `impl` or a back reference.
    fn path(&mut self) -> Option<String> {
        self.nested(|symbol| match symbol.take()? {
            'C' => symbol.identifier(),
            'N' => {
                let namespace = symbol.take()?;
                let parent = symbol.path()?;
                let name = symbol.identifier()?;
                Some(match namespace {
                    'C' if !parent.contains(CLOSURE) => format!("{parent}::{CLOSURE}"),
                    'A'..='Z' => parent,
                    _ => name,
                })
            }
            'M' => {
                symbol.impl_path()?;
                symbol.skip_type()?;
                Some(String::new())
            }
            'X' => {
                symbol.impl_path()?;
                symbol.skip_type()?;
                symbol.path()?;
                Some(String::new())
            }
            'Y' => {
                symbol.skip_type()?;
                symbol.path()?;
                Some(String::new())
            }
            'I' => {
                let name = symbol.path()?;
                symbol.until_end(|symbol| {
                    if symbol.take_if('L') {
                        symbol.skip_number()
                    } else if symbol.take_if('K') {
                        symbol.skip_constant()
                    } else {
                        symbol.skip_type()
                    }
                })?;
                Some(name)
            }
            'B' => symbol.skip_number().map(|()| String::new()),
            _ => None,
        })
    }

    fn impl_path(&mut self) -> Option<()> {
        if self.take_if('s') {
            self.skip_number()?;
        }
        self.path().map(drop)
    }

    fn until_end(&mut self, mut skip: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        while !self.take_if('E') {
            skip(self)?;
        }
        Some(())
    }

    fn skip_type(&mut self) -> Option<()> {
        self.nested(|symbol| {
            let before = symbol.rest;
            match symbol.take()? {
                'a'..='z' => Some(()),
                'A' => {
                    symbol.skip_type()?;
                    symbol.skip_constant()
                }
                'S' | 'P' | 'O' => symbol.skip_type(),
                'R' | 'Q' => {
                    if symbol.take_if('L') {
                        symbol.skip_number()?;
                    }
                    symbol.skip_type()
                }
                'T' => symbol.until_end(Self::skip_type),
                'F' => {
                    if symbol.take_if('G') {
                        symbol.skip_number()?;
                    }
                    symbol.take_if('U');
                    if symbol.take_if('K') && !symbol.take_if('C') {
                        symbol.identifier()?;
                    }
                    symbol.until_end(Self::skip_type)?;
                    symbol.skip_type()
                }
                'D' => {
                    if symbol.take_if('G') {
                        symbol.skip_number()?;
                    }
                    symbol.until_end(|symbol| {
                        if symbol.take_if('p') {
                            symbol.identifier()?;
                            symbol.skip_type()
                        } else {
                            symbol.path().map(drop)
                        }
                    })?;
                    if symbol.take_if('L') {
                        symbol.skip_number()
                    } else {
                        None
                    }
                }
                'B' => symbol.skip_number(),
                _ => {
                    symbol.rest = before;
                    symbol.path().map(drop)
                }
            }
        })
    }

    fn skip_constant(&mut self) -> Option<()> {
        self.nested(|symbol| match symbol.take()? {
            'p' => Some(()),
            'a'..='z' | 'B' => symbol.skip_number(),
            'R' | 'Q' => symbol.skip_constant(),
            'A' | 'T' => symbol.until_end(Self::skip_constant),
            _ => None,
        })
    }
}

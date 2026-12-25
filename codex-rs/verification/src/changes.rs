//! Optional, untrusted context for two complete source snapshots. The caller
//! owns authorization, identity and the final (escaped) delivery budget.
use serde::Serialize;
use std::ops::Range;
use std::path::Component;
use std::path::Path;

// A turn tracks 32 sources. Even if all qualify, their retained payloads
// together fit in one ordinary 8 MiB source snapshot.
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
const MAX_LINES: usize = 20_000;
const MAX_SPANS: usize = 4;
const MAX_TEXT_BYTES: usize = 1_280;

/// Only ordinary workspace source files, never a data dump, hidden directory,
/// alternate stream, or credential/configuration store. Other paths still get
/// the caller's existing fingerprint-only handling.
pub fn eligible_source(relative: &Path) -> bool {
    eligible_code(relative)
        || ordinary(relative)
            && matches!(
                extension(relative).as_str(),
                "html" | "css" | "scss" | "sql" | "md" | "mdx"
            )
}

/// Ordinary source that can run, unlike markup, styles and prose.
pub fn eligible_code(relative: &Path) -> bool {
    ordinary(relative)
        && matches!(
            extension(relative).as_str(),
            "rs" | "c"
                | "cc"
                | "cpp"
                | "cxx"
                | "h"
                | "hh"
                | "hpp"
                | "cs"
                | "fs"
                | "java"
                | "kt"
                | "kts"
                | "scala"
                | "swift"
                | "go"
                | "zig"
                | "dart"
                | "js"
                | "jsx"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "vue"
                | "svelte"
                | "py"
                | "rb"
                | "lua"
                | "php"
                | "ps1"
                | "psm1"
                | "sh"
                | "cmd"
                | "bat"
        )
}

fn extension(relative: &Path) -> String {
    let extension = relative.extension().and_then(|ext| ext.to_str());
    extension.unwrap_or_default().to_ascii_lowercase()
}

fn ordinary(relative: &Path) -> bool {
    relative.components().all(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        !name.starts_with('.')
            && !name.ends_with([' ', '.'])
            && !name.contains(':')
            && !names_credentials(name)
    })
}

/// Names of stored credentials, in a path or beside a value.
const STORED: [&str; 10] = [
    "secret",
    "password",
    "passwd",
    "credential",
    "private_key",
    "private-key",
    "private key",
    "api_key",
    "api-key",
    "apikey",
];
/// Ordinary words in code. Only an issued-looking value beside one is a secret.
const ISSUED: [&str; 4] = ["token", "cookie", "authorization", "access_key"];
/// Published key prefixes, with the least that must follow one.
const KEY_PREFIXES: [(&str, usize); 12] = [
    ("sk-", 16),
    ("sk_", 16),
    ("rk_", 16),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghs_", 20),
    ("github_pat_", 20),
    ("glpat-", 16),
    ("xox", 16),
    ("AKIA", 12),
    ("AIza", 20),
    ("eyJ", 20),
];

fn digits(text: &str) -> usize {
    text.bytes().filter(u8::is_ascii_digit).count()
}

fn template(value: &str) -> bool {
    value.contains(['{', '}', '<', '>', '$', '(', ')', '*'])
}

fn names_credentials(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("cookie") || STORED.iter().any(|word| name.contains(word))
}

/// A credential value, not code that names one. Digests and identifiers are
/// ordinary source.
fn sensitive(line: &str) -> bool {
    line.to_ascii_lowercase().contains("-----begin")
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '/' | '_' | '-'))
            .any(|word| issued_key(word) || random(word))
        || authorizes(line)
        || line
            .match_indices("://")
            .any(|(at, mark)| url_login(&line[at + mark.len()..]))
        || line
            .match_indices(['=', ':'])
            .any(|(at, _)| assigns_secret(&line[..at], &line[at + 1..]))
}

fn issued_key(word: &str) -> bool {
    KEY_PREFIXES.iter().any(|(prefix, least)| {
        word.strip_prefix(prefix)
            .is_some_and(|rest| rest.len() >= *least && digits(rest) > 0)
    })
}

fn random(word: &str) -> bool {
    word.len() >= 32
        && word.split(['+', '/', '_', '-']).any(|run| {
            run.len() >= 20
                && digits(run) >= 2
                && run.bytes().any(|b| b.is_ascii_lowercase())
                && run.bytes().any(|b| b.is_ascii_uppercase())
        })
}

fn authorizes(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["bearer ", "basic "].iter().any(|scheme| {
        lower.match_indices(scheme).any(|(at, _)| {
            let value = line[at + scheme.len()..]
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ','))
                .next()
                .unwrap_or_default();
            // Prose follows these words with an uncapitalized word and no digits.
            value.len() >= 12
                && !template(value)
                && (digits(value) > 0 || value.bytes().skip(1).any(|b| b.is_ascii_uppercase()))
        })
    })
}

fn url_login(rest: &str) -> bool {
    let host = rest
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '`' | ')' | '>'))
        .next()
        .unwrap_or_default();
    host.rsplit_once('@')
        .and_then(|(user, _)| user.split_once(':'))
        .is_some_and(|(_, password)| !password.is_empty() && !template(password))
}

/// A quoted literal, or a script's `NAME=value`, given to a secret's name.
fn assigns_secret(left: &str, right: &str) -> bool {
    let name = left
        .rsplit([',', ';', '(', '{'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stored = STORED.iter().any(|word| name.contains(word));
    if !stored && !ISSUED.iter().any(|word| name.contains(word)) {
        return false;
    }
    let quoted = right.find(['"', '\'', '`']).filter(|&at| {
        right[..at]
            .chars()
            .all(|c| matches!(c, ' ' | '\t' | '=' | '>' | '&' | 'b' | 'r' | '#'))
    });
    let value = match quoted {
        Some(at) => right[at + 1..].split(['"', '\'', '`']).next(),
        None if name.split_whitespace().count() == 1 && !right.starts_with([' ', '=', ':']) => {
            right
                .split_whitespace()
                .next()
                .filter(|v| digits(v) > 0 && !v.contains(['.', ';']))
        }
        None => None,
    };
    value.is_some_and(|value| {
        !value.contains(char::is_whitespace)
            && !template(value)
            && if stored {
                value.len() >= 6
            } else {
                value.len() >= 12 && digits(value) >= 2
            }
    })
}

/// A label whose value is on the next line.
fn labels_secret(line: &str) -> bool {
    let line = line.trim_end().to_ascii_lowercase();
    let named = |words: &[&str]| words.iter().any(|word| line.contains(word));
    line.ends_with(':') && (named(&STORED) || named(&ISSUED))
        || line.ends_with('=') && named(&STORED)
}

/// LF-inclusive lines keep CRLF and final-newline changes distinct. The diff
/// engine must operate on these same slices, not a normalized representation.
pub struct Revisions<'a> {
    pub previous: Vec<&'a str>,
    pub observed: Vec<&'a str>,
}

fn lines(bytes: &[u8]) -> Option<Vec<&str>> {
    if bytes.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return None;
    }
    let lines = text
        .split_inclusive('\n')
        .take(MAX_LINES + 1)
        .collect::<Vec<_>>();
    (lines.len() <= MAX_LINES).then_some(lines)
}

#[derive(Serialize)]
pub struct Excerpt {
    spans: Vec<Span>,
    omitted_spans: usize,
}

#[derive(Serialize)]
struct Span {
    previous: Side,
    observed: Side,
}

#[derive(Serialize)]
struct Side {
    start_line: usize,
    text: String,
    omitted_lines: usize,
}

// A side with no lines is the insertion/deletion boundary, not missing data.
// Never invent an ellipsis inside a line, or sample unmodified neighbors.
fn side(start: usize, lines: &[&str], mut budget: usize) -> Option<Side> {
    let mut text = String::new();
    let mut shown = 0;
    for line in lines {
        if line.len() > budget {
            break;
        }
        if sensitive(line) || labels_secret(line) {
            return None;
        }
        text.push_str(line);
        budget -= line.len();
        shown += 1;
    }
    Some(Side {
        start_line: start + 1,
        text,
        omitted_lines: lines.len() - shown,
    })
}

impl<'a> Revisions<'a> {
    pub fn new(previous: &'a [u8], observed: &'a [u8]) -> Option<Self> {
        Some(Self {
            previous: lines(previous)?,
            observed: lines(observed)?,
        })
    }

    /// Zero-based, half-open changed ranges only. Keep their one-based source
    /// coordinates and count omissions separately from the literal text.
    pub fn excerpt(
        &self,
        edits: impl Iterator<Item = (Range<usize>, Range<usize>)>,
    ) -> Option<Excerpt> {
        let mut result = Excerpt {
            spans: Vec::new(),
            omitted_spans: 0,
        };
        let mut remaining = MAX_TEXT_BYTES;
        for (old, new) in edits {
            let before = self.previous.get(old.clone())?;
            let after = self.observed.get(new.clone())?;
            if before == after {
                continue;
            }
            result.omitted_spans += 1;
            // A credential label can be on the preceding, unchanged line.
            if remaining == 0
                || result.spans.len() == MAX_SPANS
                || self.previous[..old.start]
                    .last()
                    .is_some_and(|line| labels_secret(line))
                || self.observed[..new.start]
                    .last()
                    .is_some_and(|line| labels_secret(line))
            {
                continue;
            }
            let share = if after.is_empty() {
                remaining
            } else {
                remaining / 2
            };
            let Some(previous) = side(old.start, before, share) else {
                continue;
            };
            let Some(observed) = side(new.start, after, remaining - previous.text.len()) else {
                continue;
            };
            let used = previous.text.len() + observed.text.len();
            if used > 0 {
                remaining -= used;
                result.omitted_spans -= 1;
                result.spans.push(Span { previous, observed });
            }
        }
        (!result.spans.is_empty()).then_some(result)
    }
}

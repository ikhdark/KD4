//! Owns the recognition of a credential in source text.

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

pub(super) fn names_credentials(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("cookie") || STORED.iter().any(|word| name.contains(word))
}

/// A credential value, not code that names one. Digests and identifiers are
/// ordinary source.
pub(super) fn sensitive(line: &str) -> bool {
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
pub(super) fn labels_secret(line: &str) -> bool {
    let line = line.trim_end().to_ascii_lowercase();
    let named = |words: &[&str]| words.iter().any(|word| line.contains(word));
    line.ends_with(':') && (named(&STORED) || named(&ISSUED))
        || line.ends_with('=') && named(&STORED)
}

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::LazyLock;
use regex::Regex;
use regex::RegexBuilder;

use super::Kind;
use super::MATCH_LIMIT;
use super::Notes;
use super::Transition;
use super::detail;
use super::key;

pub(super) struct Patterns {
    pub(super) paths: Option<Regex>,
    pub(super) symbols: Option<Regex>,
    pub(super) defaults: Option<Regex>,
}

impl Patterns {
    pub(super) fn new(transitions: &[Transition]) -> Result<Self, regex::Error> {
        fn compile(
            parts: BTreeSet<String>,
            ignore_case: bool,
        ) -> Result<Option<Regex>, regex::Error> {
            if parts.is_empty() {
                return Ok(None);
            }
            let mut parts: Vec<_> = parts.into_iter().collect();
            parts.sort_unstable_by_key(|part| std::cmp::Reverse(part.len()));
            RegexBuilder::new(&parts.join("|"))
                .case_insensitive(ignore_case)
                .size_limit(4 * 1024 * 1024)
                .build()
                .map(Some)
        }
        let mut paths = BTreeSet::new();
        let mut symbols = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        for item in transitions {
            match item.kind {
                Kind::Path => {
                    paths.insert(
                        item.old
                            .split('/')
                            .map(regex::escape)
                            .collect::<Vec<_>>()
                            .join(r"[/\\]"),
                    );
                    let leaf = item.old.rsplit('/').next().unwrap_or(&item.old);
                    paths.insert(regex::escape(leaf));
                }
                Kind::Symbol => {
                    symbols.insert(regex::escape(&item.old));
                    if let Some((_, leaf)) = item.old.rsplit_once("::") {
                        symbols.insert(regex::escape(leaf));
                    }
                }
                Kind::Default => {
                    defaults.insert(regex::escape(&item.old));
                }
            }
        }
        Ok(Self {
            paths: compile(paths, true)?,
            symbols: compile(symbols, false)?,
            defaults: compile(defaults, false)?,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Base {
    Root,
    Relative,
    Either,
    Unknown,
}

#[derive(Clone)]
pub(super) struct Reference {
    pub(super) range: Range<usize>,
    pub(super) base: Base,
}

fn capture_refs(regex: &Regex, source: &str, base: Base, refs: &mut Vec<Reference>) -> bool {
    for captures in regex.captures_iter(source) {
        if refs.len() == MATCH_LIMIT {
            return false;
        }
        if let Some(value) = captures.iter().skip(1).flatten().next() {
            if matches!(base, Base::Relative) {
                let Some(full) = captures.get(0) else { return false };
                let start = full.start();
                let end = value.start();
                if source[start..end].trim_start().starts_with("//") {
                    continue;
                }
            }
            refs.push(Reference {
                range: value.range(),
                base,
            });
        }
    }
    true
}

pub(super) fn references(path: &str, source: &str, refs: &mut Vec<Reference>) -> bool {
    static MARKDOWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)(?:\]\([ \t]*|^[ \t]*\[[^\]\r\n]+\]:[ \t]*)(?:<([^>\r\n]+)>|([^ \t\r\n)]+))",
        )
        .unwrap_or_else(|error| panic!("fixed Markdown link pattern: {error:?}"))
    });
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x60([^\x60\r\n]+)\x60").unwrap_or_else(|error| panic!("fixed inline locator pattern: {error:?}"))
    });
    static INCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^[^"'\r\n]*\binclude(?:_str|_bytes)?![ \t]*\([ \t]*"([^"\r\n]+)""#)
            .unwrap_or_else(|error| panic!("fixed native source include pattern: {error:?}"))
    });
    static PSSCRIPTROOT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\bJoin-Path[ \t]+\$PSScriptRoot[ \t]+(?:'([^'\r\n]+)'|"([^"\r\n]+)")"#)
            .unwrap_or_else(|error| panic!("fixed PowerShell script-relative path pattern: {error:?}"))
    });
    static CONFIG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?im)^[ \t{"']*(?:path|file|script|entrypoint|working-directory|default[-_]?path)["']?[ \t]*[:=][ \t]*(?:"([^"\r\n]+)"|'([^'\r\n]+)')"#,
    ).unwrap_or_else(|error| panic!("fixed structured path key pattern: {error:?}"))
    });
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?m)^[ \t]*(?:&[ \t]*|(?:call|source|\.)[ \t]+)(?:"([^"\r\n]+)"|'([^'\r\n]+)'|((?:\.[/\\]|\.\.[/\\])[^ \t\r\n;|&]+))"#,
    ).unwrap_or_else(|error| panic!("fixed invocation pattern: {error:?}"))
    });

    let lower = key(path);
    let ext = lower.rsplit_once('.').map_or("", |(_, suffix)| suffix);
    let docs = is_markdown(&lower);
    if docs
        && (!capture_refs(&MARKDOWN, source, Base::Relative, refs)
            || !capture_refs(&INLINE, source, Base::Root, refs))
    {
        return false;
    }
    if ext == "rs" && !capture_refs(&INCLUDE, source, Base::Relative, refs) {
        return false;
    }
    if matches!(ext, "ps1" | "psm1") && !capture_refs(&PSSCRIPTROOT, source, Base::Relative, refs) {
        return false;
    }
    if matches!(
        ext,
        "ps1" | "psm1" | "bat" | "cmd" | "sh" | "bash" | "zsh" | "fish"
    ) && !capture_refs(&SHELL, source, Base::Unknown, refs)
    {
        return false;
    }
    if matches!(
        ext,
        "toml" | "yaml" | "yml" | "json" | "jsonc" | "ini" | "cfg" | "conf"
    ) {
        let base = if lower.rsplit('/').next() == Some("cargo.toml") {
            Base::Relative
        } else {
            Base::Either
        };
        if !capture_refs(&CONFIG, source, base, refs) {
            return false;
        }
    }
    true
}

pub(super) fn qualified(value: &str) -> bool {
    value.contains("::")
        && value.split("::").all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
                && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
        })
}

pub(super) fn is_markdown(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case("readme")
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                key(ext).as_str(),
                "md" | "mdx" | "markdown" | "rst" | "adoc"
            )
        })
}

fn default_identity(label: &str) -> Option<String> {
    if !label
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'\t' | b'_' | b'-'))
    {
        return None;
    }
    let mut words = label
        .split([' ', '\t', '_', '-'])
        .filter(|word| !word.is_empty())
        .peekable();
    if words
        .peek()
        .is_some_and(|word| word.eq_ignore_ascii_case("default"))
    {
        words.next();
    }
    let key = words.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    (!key.is_empty()).then_some(key)
}

pub(super) fn named_defaults(
    path: &str,
    source: &str,
    transitions: &[Transition],
    projected: bool,
    changes: &mut Vec<(Range<usize>, String)>,
    seen: &mut Vec<Range<usize>>,
    notes: &mut Notes,
) {
    let name = path.rsplit('/').next().unwrap_or(path);
    if !name.eq_ignore_ascii_case("readme")
        && !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(key(ext).as_str(), "md" | "mdx" | "markdown"))
    {
        return;
    }
    let mut labels: BTreeMap<(String, &str), Option<&str>> = BTreeMap::new();
    for item in transitions.iter().filter(|item| item.kind == Kind::Default) {
        let Some(identity) = item.default_key.as_deref().and_then(default_identity) else {
            continue;
        };
        let new_value = item.new.as_deref();
        labels
            .entry((identity, &item.old))
            .and_modify(|prior| {
                if *prior != new_value {
                    *prior = None;
                }
            })
            .or_insert(new_value);
    }
    if labels.is_empty() {
        return;
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut html_comment = false;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        if fence.is_none() && (html_comment || line.contains("<!--")) {
            let mut rest = line;
            while let Some((_, next)) = rest.split_once(if html_comment { "-->" } else { "<!--" }) {
                rest = next;
                html_comment = !html_comment;
            }
            continue;
        }
        let content = line.trim_start_matches(' ');
        if line.len() - content.len() <= 3
            && let Some(marker @ (b'\x60' | b'~')) = content.as_bytes().first().copied()
        {
            let run = content.bytes().take_while(|byte| *byte == marker).count();
            if run >= 3 {
                match fence {
                    None => fence = Some((marker, run)),
                    Some((open, length))
                        if open == marker && run >= length && content[run..].trim().is_empty() =>
                    {
                        fence = None
                    }
                    _ => {}
                }
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        // A single standalone marker at the beginning of a line is distinct
        // from prose examples or inline values with a coincident spelling.
        let Some((label, rest)) = line.split_once(':') else {
            continue;
        };
        if !label
            .as_bytes()
            .get(..8)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"Default "))
        {
            continue;
        }
        let Some(identity) = default_identity(label) else {
            continue;
        };
        let value = rest.trim();
        let Some(old) = value
            .strip_prefix('\x60')
            .and_then(|value| value.strip_suffix('\x60'))
        else {
            continue;
        };
        if old.contains('\x60') || old.trim() != old {
            continue;
        }
        let Some(Some(new)) = labels.get(&(identity, old)).copied() else {
            continue;
        };
        if new.contains(['\x60', '\n', '\r', '\0']) || new.trim() != new {
            continue;
        }
        let value_start = start + label.len() + 1 + (rest.len() - rest.trim_start().len()) + 1;
        let range = value_start..value_start + old.len();
        if seen.len() == MATCH_LIMIT {
            // Fall back to the scanner's bounded literal diagnostics.
            notes.gap(
                path,
                "named default reference count exceeds analysis budget",
            );
            changes.clear();
            seen.clear();
            return;
        }
        seen.push(range.clone());
        if new == old {
            continue;
        }
        if projected {
            detail(
                path,
                source,
                value_start,
                "submitted postimage still names the old default",
                notes,
            );
        } else {
            changes.push((range, new.to_owned()));
        }
    }
}

//! Owns where the sources of a package name its dependencies, as far as their text shows it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Instant;

use aho_corasick::AhoCorasick;

use crate::package::Ecosystem;
use crate::package::Package;
use crate::package::Patch;
use crate::package::is_within;
use crate::tree::Tree;

const MAX_THREADS: usize = 8;
const CARGO_SOURCES: &[&str] = &["rs"];
const NPM_SOURCES: &[&str] = &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "vue", "svelte", "astro"];
const PYTHON_SOURCES: &[&str] = &["py", "pyi"];
/// How far back the start of a line is looked for. A bundle can be one line of many megabytes.
const LINE_REACH: usize = 1024;
/// How many matches are judged between two looks at the clock.
const MATCHES_PER_LOOK: usize = 4096;

#[derive(Default)]
pub(crate) struct Usage {
    pub(crate) files: usize,
    pub(crate) lines: usize,
    /// How often each file refers to a dependency in code, by the name that sources use.
    pub(crate) references: BTreeMap<String, BTreeMap<String, usize>>,
    /// Names that occur anywhere outside of whole-line comments. Attributes and macros can use a
    /// dependency in ways that do not look like a reference.
    pub(crate) mentioned: BTreeSet<String>,
}

pub(crate) fn is_source(ecosystem: Ecosystem, path: &str) -> bool {
    let extensions = match ecosystem {
        Ecosystem::Cargo => CARGO_SOURCES,
        Ecosystem::Npm => NPM_SOURCES,
        Ecosystem::Python => PYTHON_SOURCES,
    };
    path.rsplit_once('.').is_some_and(|(_, extension)| extensions.contains(&extension))
}

/// Read the sources of these packages and look for these names in them. The flag says whether the time
/// was enough for all.
pub(crate) fn scan(
    tree: &Tree,
    packages: &[Package],
    patches: &[Patch],
    wanted: &BTreeMap<usize, BTreeSet<String>>,
    deadline: Instant,
) -> (BTreeMap<usize, Usage>, bool) {
    let directories = packages.iter().map(|package| package.directory.as_str());
    let directories = directories.chain(patches.iter().filter_map(|patch| patch.directory.as_deref())).collect::<BTreeSet<_>>();
    let mut searches = BTreeMap::new();
    let mut files = Vec::new();
    for (at, names) in wanted {
        let package = &packages[*at];
        let names = names.iter().map(String::as_str).collect::<Vec<_>>();
        searches.insert(*at, (AhoCorasick::new(&names).ok(), names));
        let inner = directories.iter().filter(|inner| **inner != package.directory && is_within(inner, &package.directory)).collect::<Vec<_>>();
        let own = tree.within(&package.directory).iter().filter(|path| is_source(package.ecosystem, path));
        files.extend(own.filter(|path| !inner.iter().any(|inner| is_within(path, inner))).map(|path| (*at, path.as_str())));
    }
    let (next, is_complete) = (AtomicUsize::new(0), AtomicBool::new(true));
    let work = || {
        let mut found = BTreeMap::<usize, Usage>::new();
        while let Some((at, path)) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
            if Instant::now() >= deadline {
                is_complete.store(false, Ordering::Relaxed);
                break;
            }
            let Some(text) = tree.read(path) else { continue };
            let usage = found.entry(*at).or_default();
            usage.files += 1;
            usage.lines += text.iter().filter(|byte| **byte == b'\n').count();
            if let Some((Some(search), names)) = searches.get(at) {
                if !usage.read(packages[*at].ecosystem, path, &text, search, names, deadline) {
                    is_complete.store(false, Ordering::Relaxed);
                }
            }
        }
        found
    };
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_THREADS).min(files.len().max(1));
    let parts = std::thread::scope(|scope| {
        #[expect(clippy::needless_collect, reason = "Every thread has to start before the first is joined")]
        let running = (0..threads).map(|_| scope.spawn(work)).collect::<Vec<_>>();
        running.into_iter().filter_map(|thread| thread.join().ok()).collect::<Vec<_>>()
    });
    let mut all = wanted.keys().map(|at| (*at, Usage::default())).collect::<BTreeMap<_, _>>();
    for (at, part) in parts.into_iter().flatten() {
        let usage = all.entry(at).or_default();
        usage.files += part.files;
        usage.lines += part.lines;
        usage.mentioned.extend(part.mentioned);
        for (name, files) in part.references {
            usage.references.entry(name).or_default().extend(files);
        }
    }
    (all, is_complete.into_inner())
}

impl Usage {
    /// Whether the time was enough for the whole file.
    fn read(&mut self, ecosystem: Ecosystem, path: &str, text: &[u8], search: &AhoCorasick, names: &[&str], deadline: Instant) -> bool {
        for (count, hit) in search.find_overlapping_iter(text).enumerate() {
            if count % MATCHES_PER_LOOK == MATCHES_PER_LOOK - 1 && Instant::now() >= deadline {
                return false;
            }
            if !is_whole(ecosystem, text, hit.start(), hit.end()) || is_comment(ecosystem, text, hit.start()) {
                continue;
            }
            let name = names[hit.pattern().as_usize()];
            if !self.mentioned.contains(name) {
                self.mentioned.insert(name.to_owned());
            }
            if refers(ecosystem, text, hit.start(), hit.end()) {
                let files = self.references.entry(name.to_owned()).or_default();
                *files.entry(path.to_owned()).or_default() += 1;
            }
        }
        true
    }

    pub(crate) fn mentions(&self, name: &str) -> bool {
        self.mentioned.contains(name)
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether the match is a name and not a part of a longer one.
fn is_whole(ecosystem: Ecosystem, text: &[u8], start: usize, end: usize) -> bool {
    let is_part = |byte: u8| is_word(byte) || (ecosystem == Ecosystem::Npm && matches!(byte, b'-' | b'@'));
    !start.checked_sub(1).is_some_and(|before| is_part(text[before])) && !text.get(end).is_some_and(|after| is_part(*after))
}

fn line_before(text: &[u8], at: usize) -> &[u8] {
    let reach = at.saturating_sub(LINE_REACH);
    let start = text[reach..at].iter().rposition(|byte| *byte == b'\n').map_or(reach, |end| reach + end + 1);
    text[start..at].trim_ascii_start()
}

fn is_comment(ecosystem: Ecosystem, text: &[u8], at: usize) -> bool {
    let mark: &[u8] = if ecosystem == Ecosystem::Python { b"#" } else { b"//" };
    line_before(text, at).starts_with(mark)
}

/// Whether code at this place uses the package, and not something else that has its name.
fn refers(ecosystem: Ecosystem, text: &[u8], start: usize, end: usize) -> bool {
    let before = text[..start].trim_ascii_end();
    match ecosystem {
        Ecosystem::Cargo => {
            // `module::url::Url` names a module. `::url::Url` names the package.
            let outer = before.strip_suffix(b"::").map(<[u8]>::trim_ascii_end);
            if outer.and_then(<[u8]>::last).is_some_and(|byte| is_word(*byte) || *byte == b'>') {
                return false;
            }
            text[end..].trim_ascii_start().starts_with(b"::") || before.ends_with(b" crate") || {
                let line = line_before(text, start).trim_ascii_end();
                line == b"use" || line.ends_with(b" use")
            }
        }
        Ecosystem::Npm => {
            let is_quote = |byte: &u8| matches!(byte, b'"' | b'\'' | b'`');
            start.checked_sub(1).is_some_and(|before| is_quote(&text[before]))
                && text.get(end).is_some_and(|after| is_quote(after) || *after == b'/')
        }
        Ecosystem::Python => {
            let line = line_before(text, start);
            line.trim_ascii_end() == b"from" || line.starts_with(b"import ")
        }
    }
}

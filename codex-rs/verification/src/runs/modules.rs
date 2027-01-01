//! Owns which files a compiler reads by itself with the sources that it is given: the modules and
//! headers that these name, and the files that they embed.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;

use super::crates::package_above;
use super::edit::Edit;
use super::names::file_key;
use super::names::has_ending;

pub(super) const RUST: &[&str] = &["rs"];
pub(super) const C: &[&str] = &["c", "cc", "cpp", "cxx", "h", "hh", "hpp"];
const EMBEDS: &[&str] = &["include", "include_str", "include_bytes"];
/// Where one of these stands instead of an item, it declares no modules beside those in its arguments.
const PLAIN_MACROS: &[&str] = &["bitflags", "cfg_if", "compile_error", "lazy_static", "macro_rules", "thread_local"];
/// Cargo sets it for the sources that it compiles.
const PACKAGE_FOLDER: &str = "CARGO_MANIFEST_DIR";
const MAX_SOURCE_BYTES: u64 = 512 * 1024;
const MAX_FILES: usize = 400;

/// What a compiler reads, as far as its sources tell.
#[derive(Clone, Default)]
pub(super) struct Inputs {
    pub(super) files: BTreeSet<PathBuf>,
    keys: BTreeSet<String>,
    /// The folders of the files that it was given, as keys.
    places: BTreeSet<String>,
    /// It can read more, because something in the sources could not be followed.
    pub(super) is_partial: bool,
}

/// A file that a source takes in, and whether it looks for its own modules in its folder, as the first
/// file of a program and a `mod.rs` do.
type Taken = (PathBuf, bool);

impl Inputs {
    /// `folders` are those in which it looks for headers.
    pub(super) fn of(given: Vec<PathBuf>, folders: &[PathBuf]) -> Self {
        let places = given.iter().filter_map(|file| file.parent()).map(file_key).collect();
        // The compilers of other languages find the files of a program by themselves.
        let is_partial = given.iter().any(|file| !has_ending(file, RUST) && !has_ending(file, C));
        let mut inputs = Self { places, is_partial, ..Self::default() };
        let mut open = given.into_iter().map(|file| (file, true)).collect::<Vec<_>>();
        while let Some((file, is_first)) = open.pop() {
            if inputs.files.len() == MAX_FILES {
                inputs.is_partial = true;
                break;
            }
            if inputs.files.insert(file.clone()) {
                inputs.keys.insert(file_key(&file));
                let found = inputs.read(&file, is_first, folders);
                open.extend(found.into_iter().filter_map(|(file, is_first)| Some((std::path::absolute(file).ok()?, is_first))));
            }
        }
        inputs
    }

    /// Whether the compiler read the edited file. What could not be followed can only lie beside a file
    /// that it was given.
    pub(super) fn hold(&self, edit: &Edit) -> bool {
        let is_open = self.is_partial || edit.deleted;
        self.keys.contains(&edit.key) || is_open && self.places.iter().any(|place| edit.is_beside(place))
    }

    fn read(&mut self, source: &Path, is_first: bool, folders: &[PathBuf]) -> Vec<Taken> {
        let is_rust = has_ending(source, RUST);
        if !is_rust && !has_ending(source, C) {
            return Vec::new();
        }
        let is_small = source.metadata().is_ok_and(|metadata| metadata.len() <= MAX_SOURCE_BYTES);
        let Some(bytes) = is_small.then(|| std::fs::read(source).ok()).flatten() else {
            self.is_partial = true;
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_start_matches('\u{feff}');
        let (found, is_complete) = if is_rust { rust(source, is_first, text) } else { c(source, folders, text) };
        self.is_partial |= !is_complete;
        found
    }
}

fn c(source: &Path, folders: &[PathBuf], text: &str) -> (Vec<Taken>, bool) {
    let folder = source.parent().unwrap_or(source);
    let (mut found, mut is_complete) = (Vec::new(), true);
    for line in text.lines() {
        let directive = line.trim_start().strip_prefix('#').map(str::trim_start);
        let Some(name) = directive.and_then(|directive| directive.strip_prefix("include")).map(str::trim_start) else {
            continue;
        };
        let system = name.strip_prefix('<').and_then(|name| name.split('>').next());
        let own = name.strip_prefix('"').and_then(|name| name.split('"').next());
        let places = || std::iter::once(folder).chain(folders.iter().map(PathBuf::as_path));
        let file = system.or(own).and_then(|name| places().map(|place| place.join(name)).find(|file| file.is_file()));
        // The system has folders of its own for the headers in angle brackets.
        is_complete &= file.is_some() || system.is_some();
        found.extend(file.map(|file| (file, false)));
    }
    (found, is_complete)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    /// The content of a string.
    Text(&'a str),
    Sign(char),
    Comment { start: usize, end: usize },
}

use Token::Sign;
use Token::Text;
use Token::Word;

/// The modules and files that a Rust source names, and whether that is everything it takes in.
fn rust(source: &Path, is_first: bool, text: &str) -> (Vec<Taken>, bool) {
    let folder = source.parent().unwrap_or(source);
    let own_folder = if is_first { folder.to_path_buf() } else { source.with_extension("") };
    let tokens = tokens(text).filter(|token| !matches!(token, Token::Comment { .. })).collect::<Vec<_>>();
    let (mut found, mut is_complete) = (Vec::new(), true);
    // The open braces, with the name of the module that one of them holds.
    let mut scopes = Vec::<Option<&str>>::new();
    // The files that attributes give the next module.
    let mut paths = Vec::new();
    for at in 0..tokens.len() {
        let next = &tokens[at + 1..];
        match (tokens[at], next) {
            (Word("path"), [Sign('='), Text(path), ..]) => paths.push(*path),
            (Word("mod"), [Word(name), Sign(';'), ..]) => {
                let modules = scopes.iter().flatten().collect::<PathBuf>();
                let place = own_folder.join(&modules);
                let base = if modules.as_os_str().is_empty() { folder } else { &place };
                let given = paths.iter().map(|path| (base.join(path), true));
                let usual = [(place.join(format!("{name}.rs")), false), (place.join(name).join("mod.rs"), true)];
                let files = given.chain(usual).filter(|(file, _)| file.is_file()).collect::<Vec<_>>();
                is_complete &= !files.is_empty();
                found.extend(files);
            }
            (Sign('{'), _) => {
                let module = match tokens[..at] {
                    [.., Word("mod"), Word(name)] => Some(name),
                    _ => None,
                };
                // An attribute gives such a module another folder.
                is_complete &= module.is_none() || paths.is_empty();
                scopes.push(module);
            }
            (Sign('}'), _) => {
                scopes.pop();
            }
            (Word(name), [Sign('!'), Sign('(' | '[' | '{'), arguments @ ..]) if EMBEDS.contains(&name) => {
                let file = embedded(arguments, source, folder);
                is_complete &= file.is_some();
                found.extend(file.map(|file| (file, true)));
            }
            (Word(name), [Sign('!'), ..]) => {
                // A macro in the place of an item can declare modules that nobody sees here.
                let is_item = scopes.iter().all(Option::is_some) && starts_item(&tokens[..at]);
                is_complete &= !is_item || PLAIN_MACROS.contains(&name);
            }
            _ => {}
        }
        if matches!(tokens[at], Sign(';' | '{' | '}')) {
            paths.clear();
        }
    }
    (found, is_complete)
}

/// Whether an item starts behind these tokens, apart from the path of a macro such as `automod::`.
fn starts_item(before: &[Token<'_>]) -> bool {
    match before {
        [rest @ .., Word(_), Sign(':'), Sign(':')] => starts_item(rest),
        [rest @ .., Sign(':'), Sign(':')] => starts_item(rest),
        [] | [.., Sign(';' | '{' | '}' | ']')] => true,
        _ => false,
    }
}

/// The file that an `include` names. None if only the build knows it.
fn embedded(arguments: &[Token<'_>], source: &Path, folder: &Path) -> Option<PathBuf> {
    let file = match arguments {
        [Text(name), Sign(')' | ']' | '}') | Sign(','), ..] => folder.join(name),
        [Word("concat"), Sign('!'), Sign('('), Word("env"), Sign('!'), Sign('('), Text(PACKAGE_FOLDER), Sign(')'), Sign(','), Text(name), Sign(')' | ','), ..] => {
            package_above(source)?.join(name.trim_start_matches(['/', '\\']))
        }
        _ => return None,
    };
    file.is_file().then_some(file)
}

/// Use the same lexical boundaries as module discovery. Strings, including raw strings
/// containing comment markers, may carry paths and build-script inputs.
pub(super) fn rust_comments(text: &str) -> impl Iterator<Item = Range<usize>> {
    tokens(text).filter_map(|token| match token {
        Token::Comment { start, end } => Some(start..end),
        _ => None,
    })
}

fn tokens(text: &str) -> impl Iterator<Item = Token<'_>> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        let char = rest.chars().next()?;
        let is_word = |char: char| char.is_alphanumeric() || char == '_';
        let (length, token) = if rest.starts_with("//") || rest.starts_with("/*") {
            let start = text.len() - rest.len();
            let length = if rest.starts_with("//") { rest.find('\n').unwrap_or(rest.len()) } else { comment(rest) };
            (length, Some(Token::Comment { start, end: start + length }))
        } else if let Some((start, end, length)) = raw_text(rest) {
            (length, Some(Text(&rest[start..end])))
        } else if char == '"' {
            let end = text_end(&rest[1..]);
            ((end + 2).min(rest.len()), Some(Text(&rest[1..1 + end])))
        } else if char == '\'' {
            (character(rest), None)
        } else if is_word(char) {
            let end = rest.find(|char| !is_word(char)).unwrap_or(rest.len());
            // A raw name such as `r#type` is the name behind it.
            if &rest[..end] != "r" || !rest[end..].starts_with('#') {
                (end, Some(Word(&rest[..end])))
            } else {
                (end + 1, None)
            }
        } else {
            (char.len_utf8(), (!char.is_whitespace()).then_some(Sign(char)))
        };
        rest = &rest[length..];
        if token.is_some() {
            return token;
        }
    })
}

/// The length of the comment at the start, with the comments inside it.
fn comment(text: &str) -> usize {
    let mut depth = 0_usize;
    let mut at = 0;
    while at < text.len() {
        let rest = &text.as_bytes()[at..];
        match rest {
            [b'/', b'*', ..] => (depth, at) = (depth + 1, at + 2),
            [b'*', b'/', ..] => (depth, at) = (depth - 1, at + 2),
            _ => at += 1,
        }
        if depth == 0 {
            return at;
        }
    }
    text.len()
}

/// Where the content of the raw string at the start begins and ends, and its whole length.
fn raw_text(text: &str) -> Option<(usize, usize, usize)> {
    let letters = text.strip_prefix(['b', 'c']).unwrap_or(text).strip_prefix('r')?;
    let hashes = letters.len() - letters.trim_start_matches('#').len();
    let content = letters[hashes..].strip_prefix('"')?;
    let start = text.len() - content.len();
    let close = format!("\"{}", "#".repeat(hashes));
    let end = start + content.find(&close).unwrap_or(content.len());
    Some((start, end, (end + close.len()).min(text.len())))
}

/// Where a string ends that starts before the text.
fn text_end(text: &str) -> usize {
    let mut is_escaped = false;
    for (at, char) in text.char_indices() {
        match char {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            '"' => return at,
            _ => {}
        }
    }
    text.len()
}

/// The length of the character at the start. Of a lifetime it is only the sign.
fn character(text: &str) -> usize {
    let mut chars = text.char_indices().skip(1);
    match chars.next() {
        // The escaped character itself can be the sign that ends it.
        Some((_, '\\')) => chars.skip(1).find(|(_, char)| *char == '\'').map_or(text.len(), |(at, _)| at + 1),
        Some(_) => chars.next().filter(|(_, char)| *char == '\'').map_or(1, |(at, _)| at + 1),
        None => 1,
    }
}

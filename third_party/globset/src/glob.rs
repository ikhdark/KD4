use std::fmt::Write;
use std::path::{Path, is_separator};

use regex_automata::meta::Regex;

use crate::{Candidate, Error, ErrorKind, new_regex};

/// Describes a matching strategy for a particular pattern.
///
/// This provides a way to more quickly determine whether a pattern matches
/// a particular file path in a way that scales with a large number of
/// patterns. For example, if many patterns are of the form `*.ext`, then it's
/// possible to test whether any of those patterns matches by looking up a
/// file path's extension in a hash table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MatchStrategy {
    /// A pattern matches if and only if the entire file path matches this
    /// literal string.
    Literal(String),
    /// A pattern matches if and only if the file path's basename matches this
    /// literal string.
    BasenameLiteral(String),
    /// A pattern matches if and only if the file path's extension matches this
    /// literal string.
    Extension(String),
    /// A pattern matches if and only if this prefix literal is a prefix of the
    /// candidate file path.
    Prefix(String),
    /// A pattern matches if and only if this prefix literal is a prefix of the
    /// candidate file path.
    ///
    /// An exception: if `component` is true, then `suffix` must appear at the
    /// beginning of a file path or immediately following a `/`.
    Suffix {
        /// The actual suffix.
        suffix: String,
        /// Whether this must start at the beginning of a path component.
        component: bool,
    },
    /// A pattern matches only if the given extension matches the file path's
    /// extension. Note that this is a necessary but NOT sufficient criterion.
    /// Namely, if the extension matches, then a full regex search is still
    /// required.
    RequiredExtension(String),
    /// A regex that only needs to inspect the final path component.
    BasenameRegex(String),
    /// A regex needs to be used for matching.
    Regex,
}

impl MatchStrategy {
    /// Returns a matching strategy for the given pattern.
    pub(crate) fn new(pat: &Glob) -> MatchStrategy {
        if let Some(lit) = pat.basename_literal() {
            MatchStrategy::BasenameLiteral(lit)
        } else if let Some(lit) = pat.literal() {
            MatchStrategy::Literal(lit)
        } else if let Some(ext) = pat.ext() {
            MatchStrategy::Extension(ext)
        } else if let Some(prefix) = pat.prefix() {
            MatchStrategy::Prefix(prefix)
        } else if let Some((suffix, component)) = pat.suffix() {
            MatchStrategy::Suffix { suffix, component }
        } else if let Some(ext) = pat.required_ext() {
            MatchStrategy::RequiredExtension(ext)
        } else if let Some(re) = pat.basename_regex() {
            MatchStrategy::BasenameRegex(re)
        } else {
            MatchStrategy::Regex
        }
    }
}

/// Glob represents a successfully parsed shell glob pattern.
///
/// It cannot be used directly to match file paths, but it can be converted
/// to a regular expression string or a matcher.
///
/// With the `serde1` feature, the legacy Serde representation is the pattern
/// string alone. It is read using the destination platform's default options.
/// Use [`crate::ConfiguredGlob`] (also provided by `serde1`) to persist options.
#[derive(Clone, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct Glob {
    glob: String,
    re: String,
    opts: GlobOptions,
    tokens: Tokens,
}

impl AsRef<Glob> for Glob {
    fn as_ref(&self) -> &Glob {
        self
    }
}

impl PartialEq for Glob {
    fn eq(&self, other: &Glob) -> bool {
        self.glob == other.glob && self.opts == other.opts
    }
}

impl std::hash::Hash for Glob {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.glob.hash(state);
        self.opts.hash(state);
    }
}

impl std::fmt::Debug for Glob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() {
            f.debug_struct("Glob")
                .field("glob", &self.glob)
                .field("re", &self.re)
                .field("opts", &self.opts)
                .field("tokens", &self.tokens)
                .finish()
        } else {
            f.debug_tuple("Glob").field(&self.glob).finish()
        }
    }
}

impl std::fmt::Display for Glob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.glob.fmt(f)
    }
}

impl std::str::FromStr for Glob {
    type Err = Error;

    fn from_str(glob: &str) -> Result<Self, Self::Err> {
        Self::new(glob)
    }
}

/// A matcher for a single pattern.
#[derive(Clone, Debug)]
pub struct GlobMatcher {
    /// The underlying pattern.
    pat: Glob,
    /// The pattern, as a compiled regex.
    re: Regex,
}

impl GlobMatcher {
    /// Tests whether the given path matches this pattern or not.
    pub fn is_match<P: AsRef<Path>>(&self, path: P) -> bool {
        self.is_match_candidate(&Candidate::new(path.as_ref()))
    }

    /// Tests whether the given path matches this pattern or not.
    pub fn is_match_candidate(&self, path: &Candidate<'_>) -> bool {
        self.re.is_match(&path.path)
    }

    /// Returns the `Glob` used to compile this matcher.
    pub fn glob(&self) -> &Glob {
        &self.pat
    }
}

/// A builder for a pattern.
///
/// This builder enables configuring the match semantics of a pattern. For
/// example, one can make matching case insensitive.
///
/// The lifetime `'a` refers to the lifetime of the pattern string.
#[derive(Clone, Debug)]
pub struct GlobBuilder<'a> {
    /// The glob pattern to compile.
    glob: &'a str,
    /// Options for the pattern.
    opts: GlobOptions,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
struct GlobOptions {
    /// Whether to match case insensitively.
    case_insensitive: bool,
    /// Whether to require a literal separator to match a separator in a file
    /// path. e.g., when enabled, `*` won't match `/`.
    literal_separator: bool,
    /// Whether or not to use `\` to escape special characters.
    /// e.g., when enabled, `\*` will match a literal `*`.
    backslash_escape: bool,
    /// Whether or not an empty case in an alternate will be removed.
    /// e.g., when enabled, `{,a}` will match "" and "a".
    empty_alternates: bool,
    /// Whether or not an unclosed character class is allowed. When an unclosed
    /// character class is found, the opening `[` is treated as a literal `[`.
    /// When this isn't enabled, an opening `[` without a corresponding `]` is
    /// treated as an error.
    allow_unclosed_class: bool,
}

impl GlobOptions {
    fn default() -> GlobOptions {
        GlobOptions {
            case_insensitive: false,
            literal_separator: false,
            backslash_escape: !is_separator('\\'),
            empty_alternates: false,
            allow_unclosed_class: false,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
struct Tokens(Vec<Token>);

impl std::ops::Deref for Tokens {
    type Target = Vec<Token>;
    fn deref(&self) -> &Vec<Token> {
        &self.0
    }
}

impl std::ops::DerefMut for Tokens {
    fn deref_mut(&mut self) -> &mut Vec<Token> {
        &mut self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
enum Token {
    Literal(char),
    Any,
    ZeroOrMore,
    RecursivePrefix,
    RecursiveBranchEnd,
    RecursiveSuffix,
    RecursiveZeroOrMore,
    Class { negated: bool, ranges: Vec<(char, char)> },
    Alternates(Vec<Tokens>),
}

impl Glob {
    /// Builds a new pattern with default options.
    pub fn new(glob: &str) -> Result<Glob, Error> {
        GlobBuilder::new(glob).build()
    }

    /// Returns a matcher for this pattern.
    ///
    /// # Panics
    ///
    /// Panics if regex compilation fails, for example if the compiled
    /// pattern exceeds the regex engine's size limit. Use
    /// [`Glob::try_compile_matcher`] to handle such errors.
    pub fn compile_matcher(&self) -> GlobMatcher {
        self.try_compile_matcher().expect("failed to compile glob matcher")
    }

    /// Compiles a matcher, returning an error if the regex cannot be built.
    pub fn try_compile_matcher(&self) -> Result<GlobMatcher, Error> {
        self.try_compile_with(new_regex)
    }

    fn try_compile_with(
        &self,
        compile: impl FnOnce(&str) -> Result<Regex, Error>,
    ) -> Result<GlobMatcher, Error> {
        let re = compile(&self.re).map_err(|mut err| {
            err.glob = Some(self.glob.clone());
            err
        })?;
        Ok(GlobMatcher { pat: self.clone(), re })
    }

    #[cfg(feature = "serde1")]
    pub(crate) fn serde_options(&self) -> [bool; 5] {
        [
            self.opts.case_insensitive,
            self.opts.literal_separator,
            self.opts.backslash_escape,
            self.opts.empty_alternates,
            self.opts.allow_unclosed_class,
        ]
    }

    /// Returns the original glob pattern used to build this pattern.
    pub fn glob(&self) -> &str {
        &self.glob
    }

    /// Returns the regular expression string for this glob.
    ///
    /// Note that regular expressions for globs are intended to be matched on
    /// arbitrary bytes (`&[u8]`) instead of Unicode strings (`&str`). In
    /// particular, globs are frequently used on file paths, where there is no
    /// general guarantee that file paths are themselves valid UTF-8. As a
    /// result, callers will need to ensure that they are using a regex API
    /// that can match on arbitrary bytes. For example, the
    /// [`regex`](https://crates.io/regex)
    /// crate's
    /// [`Regex`](https://docs.rs/regex/*/regex/struct.Regex.html)
    /// API is not suitable for this since it matches on `&str`, but its
    /// [`bytes::Regex`](https://docs.rs/regex/*/regex/bytes/struct.Regex.html)
    /// API is suitable for this.
    pub fn regex(&self) -> &str {
        &self.re
    }

    /// Returns the pattern as a literal if and only if the pattern must match
    /// an entire path exactly.
    ///
    /// The basic format of these patterns is `{literal}`.
    fn literal(&self) -> Option<String> {
        if self.opts.case_insensitive {
            return None;
        }
        let mut lit = String::new();
        for t in &*self.tokens {
            let Token::Literal(c) = *t else { return None };
            lit.push(c);
        }
        if lit.is_empty() { None } else { Some(lit) }
    }

    /// Returns an extension if this pattern matches a file path if and only
    /// if the file path has the extension returned.
    ///
    /// Note that this extension returned differs from the extension that
    /// std::path::Path::extension returns. Namely, this extension includes
    /// the '.'. Also, paths like `.rs` are considered to have an extension
    /// of `.rs`.
    fn ext(&self) -> Option<String> {
        if self.opts.case_insensitive {
            return None;
        }
        let start = match *self.tokens.first()? {
            Token::RecursivePrefix => 1,
            _ => 0,
        };
        match *self.tokens.get(start)? {
            Token::ZeroOrMore => {
                // If there was no recursive prefix, then we only permit
                // `*` if `*` can match a `/`. For example, if `*` can't
                // match `/`, then `*.c` doesn't match `foo/bar.c`.
                if start == 0 && self.opts.literal_separator {
                    return None;
                }
            }
            _ => return None,
        }
        match *self.tokens.get(start + 1)? {
            Token::Literal('.') => {}
            _ => return None,
        }
        let mut lit = ".".to_string();
        for t in self.tokens[start + 2..].iter() {
            match *t {
                Token::Literal('.') | Token::Literal('/') => return None,
                Token::Literal(c) => lit.push(c),
                _ => return None,
            }
        }
        if lit.is_empty() { None } else { Some(lit) }
    }

    /// This is like `ext`, but returns an extension even if it isn't sufficient
    /// to imply a match. Namely, if an extension is returned, then it is
    /// necessary but not sufficient for a match.
    fn required_ext(&self) -> Option<String> {
        if self.opts.case_insensitive {
            return None;
        }
        // We don't care at all about the beginning of this pattern. All we
        // need to check for is if it ends with a literal of the form `.ext`.
        let mut ext: Vec<char> = vec![]; // built in reverse
        for t in self.tokens.iter().rev() {
            match *t {
                Token::Literal('/') => return None,
                Token::Literal(c) => {
                    ext.push(c);
                    if c == '.' {
                        break;
                    }
                }
                _ => return None,
            }
        }
        if ext.last() != Some(&'.') {
            None
        } else {
            ext.reverse();
            Some(ext.into_iter().collect())
        }
    }

    /// Returns a literal prefix of this pattern if the entire pattern matches
    /// if the literal prefix matches.
    fn prefix(&self) -> Option<String> {
        if self.opts.case_insensitive {
            return None;
        }
        let (end, need_sep) = match *self.tokens.last()? {
            Token::ZeroOrMore => {
                if self.opts.literal_separator {
                    // If a trailing `*` can't match a `/`, then we can't
                    // assume a match of the prefix corresponds to a match
                    // of the overall pattern. e.g., `foo/*` with
                    // `literal_separator` enabled matches `foo/bar` but not
                    // `foo/bar/baz`, even though `foo/bar/baz` has a `foo/`
                    // literal prefix.
                    return None;
                }
                (self.tokens.len() - 1, false)
            }
            Token::RecursiveSuffix => (self.tokens.len() - 1, true),
            _ => (self.tokens.len(), false),
        };
        let mut lit = String::new();
        for t in &self.tokens[0..end] {
            let Token::Literal(c) = *t else { return None };
            lit.push(c);
        }
        if need_sep {
            lit.push('/');
        }
        if lit.is_empty() { None } else { Some(lit) }
    }

    /// Returns a literal suffix of this pattern if the entire pattern matches
    /// if the literal suffix matches.
    ///
    /// If a literal suffix is returned and it must match either the entire
    /// file path or be preceded by a `/`, then also return true. This happens
    /// with a pattern like `**/foo/bar`. Namely, this pattern matches
    /// `foo/bar` and `baz/foo/bar`, but not `foofoo/bar`. In this case, the
    /// suffix returned is `/foo/bar` (but should match the entire path
    /// `foo/bar`).
    ///
    /// When this returns true, the suffix literal is guaranteed to start with
    /// a `/`.
    fn suffix(&self) -> Option<(String, bool)> {
        if self.opts.case_insensitive {
            return None;
        }
        let mut lit = String::new();
        let (start, entire) = match *self.tokens.first()? {
            Token::RecursivePrefix => {
                // We only care if this follows a path component if the next
                // token is a literal.
                if let Some(&Token::Literal(_)) = self.tokens.get(1) {
                    lit.push('/');
                    (1, true)
                } else {
                    (1, false)
                }
            }
            _ => (0, false),
        };
        let start = match *self.tokens.get(start)? {
            Token::ZeroOrMore => {
                // If literal_separator is enabled, then a `*` can't
                // necessarily match everything, so reporting a suffix match
                // as a match of the pattern would be a false positive.
                if self.opts.literal_separator {
                    return None;
                }
                start + 1
            }
            _ => start,
        };
        for t in &self.tokens[start..] {
            let Token::Literal(c) = *t else { return None };
            lit.push(c);
        }
        if lit.is_empty() || lit == "/" { None } else { Some((lit, entire)) }
    }

    /// If this pattern only needs to inspect the basename of a file path,
    /// then the tokens corresponding to only the basename match are returned.
    ///
    /// For example, given a pattern of `**/*.foo`, only the tokens
    /// corresponding to `*.foo` are returned.
    ///
    /// Note that this will return None if any match of the basename tokens
    /// doesn't correspond to a match of the entire pattern. For example, the
    /// glob `foo` only matches when a file path has a basename of `foo`, but
    /// doesn't *always* match when a file path has a basename of `foo`. e.g.,
    /// `foo` doesn't match `abc/foo`.
    fn basename_tokens(&self) -> Option<&[Token]> {
        let start = match *self.tokens.first()? {
            Token::RecursivePrefix => 1,
            _ => {
                // With nothing to gobble up the parent portion of a path,
                // we can't assume that matching on only the basename is
                // correct.
                return None;
            }
        };
        if self.tokens[start..].is_empty() {
            return None;
        }
        for t in self.tokens[start..].iter() {
            match *t {
                Token::Literal('/') => return None,
                Token::Literal(_) => {} // OK
                Token::Any | Token::ZeroOrMore => {
                    if !self.opts.literal_separator {
                        // In this case, `*` and `?` can match a path
                        // separator, which means this could reach outside
                        // the basename.
                        return None;
                    }
                }
                Token::RecursivePrefix
                | Token::RecursiveBranchEnd
                | Token::RecursiveSuffix
                | Token::RecursiveZeroOrMore => {
                    return None;
                }
                Token::Class { negated, ref ranges } => {
                    let contains_slash = ranges
                        .iter()
                        .any(|&(start, end)| start <= '/' && '/' <= end);
                    if contains_slash != negated {
                        return None;
                    }
                }
                Token::Alternates(..) => {
                    return None;
                }
            }
        }
        Some(&self.tokens[start..])
    }

    /// Returns the pattern as a literal if and only if the pattern exclusively
    /// matches the basename of a file path *and* is a literal.
    ///
    /// The basic format of these patterns is `**/{literal}`, where `{literal}`
    /// does not contain a path separator.
    fn basename_literal(&self) -> Option<String> {
        if self.opts.case_insensitive {
            return None;
        }
        let tokens = self.basename_tokens()?;
        let mut lit = String::new();
        for t in tokens {
            let Token::Literal(c) = *t else { return None };
            lit.push(c);
        }
        Some(lit)
    }

    /// Returns a regex for the basename when it determines the whole match.
    fn basename_regex(&self) -> Option<String> {
        let tokens = self.basename_tokens()?;
        Some(Tokens::to_regex_with(&self.opts, tokens))
    }
}

impl<'a> GlobBuilder<'a> {
    /// Create a new builder for the pattern given.
    ///
    /// The pattern is not compiled until `build` is called.
    pub fn new(glob: &'a str) -> GlobBuilder<'a> {
        GlobBuilder { glob, opts: GlobOptions::default() }
    }

    /// Parses and builds the pattern.
    pub fn build(&self) -> Result<Glob, Error> {
        let mut p = Parser {
            glob: self.glob,
            alternates_stack: Vec::new(),
            alternate_left: Vec::new(),
            branches: vec![Tokens::default()],
            chars: self.glob.chars().peekable(),
            prev: None,
            cur: None,
            found_unclosed_class: false,
            opts: &self.opts,
        };
        p.parse()?;
        if p.branches.is_empty() {
            // OK because of how the branches/alternate_stack are managed.
            // If we end up here, then there *must* be a bug in the parser
            // somewhere.
            unreachable!()
        } else if p.branches.len() > 1 {
            Err(Error {
                glob: Some(self.glob.to_string()),
                kind: ErrorKind::UnclosedAlternates,
            })
        } else {
            let tokens = p.branches.pop().unwrap();
            Ok(Glob {
                glob: self.glob.to_string(),
                re: Tokens::to_regex_with(&self.opts, &tokens),
                opts: self.opts,
                tokens,
            })
        }
    }

    /// Toggle whether the pattern matches case insensitively or not.
    ///
    /// This is disabled by default.
    pub fn case_insensitive(&mut self, yes: bool) -> &mut GlobBuilder<'a> {
        self.opts.case_insensitive = yes;
        self
    }

    /// Toggle whether a literal `/` is required to match a path separator.
    ///
    /// By default this is false: `*` and `?` will match `/`.
    pub fn literal_separator(&mut self, yes: bool) -> &mut GlobBuilder<'a> {
        self.opts.literal_separator = yes;
        self
    }

    /// When enabled, a back slash (`\`) may be used to escape
    /// special characters in a glob pattern. Additionally, this will
    /// prevent `\` from being interpreted as a path separator on all
    /// platforms.
    ///
    /// This is enabled by default on platforms where `\` is not a
    /// path separator and disabled by default on platforms where `\`
    /// is a path separator.
    pub fn backslash_escape(&mut self, yes: bool) -> &mut GlobBuilder<'a> {
        self.opts.backslash_escape = yes;
        self
    }

    /// Toggle whether an empty pattern in a list of alternates is accepted.
    ///
    /// For example, if this is set then the glob `foo{,.txt}` will match both
    /// `foo` and `foo.txt`.
    ///
    /// By default this is false.
    pub fn empty_alternates(&mut self, yes: bool) -> &mut GlobBuilder<'a> {
        self.opts.empty_alternates = yes;
        self
    }

    /// Toggle whether unclosed character classes are allowed. When allowed,
    /// a `[` without a matching `]` is treated literally instead of resulting
    /// in a parse error.
    ///
    /// For example, if this is set then the glob `[abc` will be treated as the
    /// literal string `[abc` instead of returning an error.
    ///
    /// By default, this is false. Generally speaking, enabling this leads to
    /// worse failure modes since the glob parser becomes more permissive. You
    /// might want to enable this when compatibility (e.g., with POSIX glob
    /// implementations) is more important than good error messages.
    pub fn allow_unclosed_class(&mut self, yes: bool) -> &mut GlobBuilder<'a> {
        self.opts.allow_unclosed_class = yes;
        self
    }
}

/// What follows a branch, including outside any enclosing braces.
#[derive(Clone, Copy)]
enum RightContext {
    End,
    Separator,
    Component,
}

impl Tokens {
    /// Convert this pattern to a string that is guaranteed to be a valid
    /// regular expression and will represent the matching semantics of this
    /// glob pattern and the options given.
    fn to_regex_with(options: &GlobOptions, tokens: &[Token]) -> String {
        let mut re = String::new();
        re.push_str("(?s-u)");
        if options.case_insensitive {
            re.push_str("(?i)");
        }
        re.push('^');
        Self::tokens_to_regex(options, tokens, &mut re, true, RightContext::End);
        re.push('$');
        re
    }

    /// Returns whether the branch consumed the separator supplied by its
    /// caller. A recursive wildcard can include that slash in its optional
    /// match, while a sibling literal still requires the slash.
    fn tokens_to_regex(
        options: &GlobOptions,
        tokens: &[Token],
        re: &mut String,
        whole_pattern: bool,
        right: RightContext,
    ) -> bool {
        if whole_pattern
            && matches!(tokens, [Token::RecursivePrefix | Token::RecursiveBranchEnd])
        {
            re.push_str(".*");
            return false;
        }
        let mut iter = tokens.iter().peekable();
        while let Some(tok) = iter.next() {
            match *tok {
                Token::Literal(c) => {
                    push_escaped_literal(c, re);
                }
                Token::Any => {
                    // One character, not one byte: `[^/]` here would never match a
                    // non-ASCII character and `??` would match a two-byte one.
                    re.push_str(if options.literal_separator {
                        r"(?:[^/\x80-\xFF]|"
                    } else {
                        r"(?:[\x00-\x7F]|"
                    });
                    re.push_str(NON_ASCII_SCALAR);
                    re.push(')');
                }
                Token::ZeroOrMore => {
                    if options.literal_separator {
                        re.push_str("[^/]*");
                    } else {
                        re.push_str(".*");
                    }
                }
                Token::RecursivePrefix => {
                    re.push_str("(?:/?|.*/)");
                }
                Token::RecursiveBranchEnd => {
                    match right {
                        RightContext::End => re.push_str(".*"),
                        RightContext::Separator => {
                            re.push_str("(?:.*/)?");
                            return true;
                        }
                        RightContext::Component => {
                            re.push_str(if options.literal_separator { "[^/]*[^/]*" } else { ".*.*" });
                        }
                    }
                }
                Token::RecursiveSuffix => {
                    if iter.peek().is_none() && matches!(right, RightContext::Separator) {
                        re.push_str("(?:/|/.*/)");
                        return true;
                    }
                    if options.literal_separator && matches!(right, RightContext::Component) {
                        // The closing brace is not the end of the component:
                        // {src/**,lib/*}.rs has no recursive suffix.
                        re.push_str("/[^/]*[^/]*");
                    } else {
                        re.push_str("/.*");
                    }
                }
                Token::RecursiveZeroOrMore => {
                    re.push_str("(?:/|/.*/)");
                }
                Token::Class { negated, ref ranges } => {
                    let mut filtered_ranges = vec![];
                    let ranges_to_use =
                        if options.literal_separator && !negated {
                            for &(start, end) in ranges {
                                if start > '/' || end < '/' {
                                    filtered_ranges.push((start, end));
                                } else if start == '/' && end == '/' {
                                    // Exclude '/'
                                } else if start == '/' && end > '/' {
                                    filtered_ranges.push(('0', end));
                                } else if start < '/' && end == '/' {
                                    filtered_ranges.push((start, '.'));
                                } else if start < '/' && end > '/' {
                                    filtered_ranges.push((start, '.'));
                                    filtered_ranges.push(('0', end));
                                }
                            }
                            &filtered_ranges
                        } else {
                            ranges
                        };

                    if ranges_to_use.is_empty() {
                        // A non-negated class that only contained '/' cannot match anything
                        // when literal_separator is enabled.
                        re.push_str("[^\\s\\S]");
                    } else {
                        // Scope Unicode mode to classes with non-ASCII
                        // members. The surrounding glob still matches bytes.
                        let unicode = ranges_to_use.iter().any(|&(_, end)| !end.is_ascii());
                        // A negated ASCII class also matches every non-ASCII
                        // character, which takes more than one byte.
                        let any_non_ascii = negated && !unicode;
                        if unicode {
                            re.push_str("(?u-i:");
                        } else if any_non_ascii {
                            re.push_str("(?:");
                        }
                        re.push('[');
                        if negated {
                            re.push('^');
                            if options.literal_separator {
                                re.push('/');
                            }
                            if any_non_ascii {
                                re.push_str(r"\x80-\xFF");
                            }
                        }
                        for &(start, end) in ranges_to_use {
                            push_class_range(start, end, unicode, re);
                            // Preserve ASCII folding without relying on the
                            // regex engine's optional Unicode folding tables.
                            if unicode && options.case_insensitive {
                                let lo = start.max('a');
                                let hi = end.min('z');
                                if lo <= hi {
                                    push_class_range(lo.to_ascii_uppercase(), hi.to_ascii_uppercase(), true, re);
                                }
                                let lo = start.max('A');
                                let hi = end.min('Z');
                                if lo <= hi {
                                    push_class_range(lo.to_ascii_lowercase(), hi.to_ascii_lowercase(), true, re);
                                }
                            }
                        }
                        re.push(']');
                        if any_non_ascii {
                            re.push('|');
                            re.push_str(NON_ASCII_SCALAR);
                        }
                        if unicode || any_non_ascii {
                            re.push(')');
                        }
                    }
                }
                Token::Alternates(ref patterns) => {
                    let following = match iter.peek() {
                        None => right,
                        Some(Token::Literal('/') | Token::RecursiveZeroOrMore | Token::RecursiveSuffix) => {
                            RightContext::Separator
                        }
                        Some(_) => RightContext::Component,
                    };
                    let mut parts = vec![];
                    let mut absorbed = false;
                    for pat in patterns {
                        let mut altre = String::new();
                        let consumed = Self::tokens_to_regex(
                            options, pat, &mut altre, whole_pattern && tokens.len() == 1, following,
                        );
                        if !altre.is_empty() || options.empty_alternates {
                            absorbed |= consumed;
                            parts.push((altre, consumed));
                        }
                    }

                    // It is possible to have an empty set in which case the
                    // resulting alternation '()' would be an error.
                    if !parts.is_empty() {
                        re.push_str("(?:");
                        for (i, (part, consumed)) in parts.iter().enumerate() {
                            if i != 0 {
                                re.push('|');
                            }
                            re.push_str(part);
                            if absorbed && !consumed {
                                re.push('/');
                            }
                        }
                        re.push(')');
                    }
                    if absorbed {
                        // Consume just the leading slash; keep the rest of a
                        // following /**/ or /** outside the alternation.
                        match iter.next() {
                            None => return true,
                            Some(Token::Literal('/')) => {}
                            Some(Token::RecursiveZeroOrMore) => re.push_str("(?:.*/)?"),
                            Some(Token::RecursiveSuffix) => re.push_str(".*"),
                            _ => unreachable!("only separators can be absorbed"),
                        }
                    }
                }
            }
        }
        false
    }
}

/// One non-ASCII character of a UTF-8 path, as alternatives of a non-Unicode regex. Byte
/// classes keep the regex small; a Unicode class for the same set costs several times more to
/// compile.
const NON_ASCII_SCALAR: &str =
    r"[\xC2-\xDF][\x80-\xBF]|[\xE0-\xEF][\x80-\xBF]{2}|[\xF0-\xF4][\x80-\xBF]{3}";

/// Append an escaped literal to a non-Unicode regex.
fn push_escaped_literal(c: char, re: &mut String) {
    if c.is_ascii() {
        regex_syntax::escape_into(c.encode_utf8(&mut [0; 4]), re);
    } else {
        for b in c.encode_utf8(&mut [0; 4]).bytes() {
            write!(re, "\\x{b:02x}").unwrap();
        }
    }
}

fn push_class_range(start: char, end: char, unicode: bool, re: &mut String) {
    fn push(c: char, unicode: bool, re: &mut String) {
        if unicode {
            regex_syntax::escape_into(c.encode_utf8(&mut [0; 4]), re);
        } else {
            push_escaped_literal(c, re);
        }
    }

    push(start, unicode, re);
    if start != end {
        re.push('-');
        push(end, unicode, re);
    }
}

#[derive(Clone, Copy)]
enum LeftContext {
    Start,
    Separator,
    Component,
}

struct Parser<'a> {
    /// The glob to parse.
    glob: &'a str,
    /// Marks the index in `stack` where the alternation started.
    alternates_stack: Vec<usize>,
    /// The left context shared by each branch of the enclosing alternation.
    alternate_left: Vec<LeftContext>,
    /// The set of active alternation branches being parsed.
    /// Tokens are added to the end of the last one.
    branches: Vec<Tokens>,
    /// A character iterator over the glob pattern to parse.
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    /// The previous character seen.
    prev: Option<char>,
    /// The current character.
    cur: Option<char>,
    /// Whether we failed to find a closing `]` for a character
    /// class. This can only be true when `GlobOptions::allow_unclosed_class`
    /// is enabled. When enabled, it is impossible to ever parse another
    /// character class with this glob. That's because classes cannot be
    /// nested *and* the only way this happens is when there is never a `]`.
    ///
    /// We track this state so that we don't end up spending quadratic time
    /// trying to parse something like `[[[[[[[[[[[[[[[[[[[[[[[...`.
    found_unclosed_class: bool,
    /// Glob options, which may influence parsing.
    opts: &'a GlobOptions,
}

impl<'a> Parser<'a> {
    fn error(&self, kind: ErrorKind) -> Error {
        Error { glob: Some(self.glob.to_string()), kind }
    }

    fn parse(&mut self) -> Result<(), Error> {
        while let Some(c) = self.bump() {
            match c {
                '?' => self.push_token(Token::Any)?,
                '*' => self.parse_star()?,
                '[' if !self.found_unclosed_class => self.parse_class()?,
                '{' => self.push_alternate()?,
                '}' => self.pop_alternate()?,
                ',' => self.parse_comma()?,
                '\\' => self.parse_backslash()?,
                c => self.push_token(Token::Literal(c))?,
            }
        }
        Ok(())
    }

    fn push_alternate(&mut self) -> Result<(), Error> {
        // Bound alternate nesting so recursive token-to-regex compilation and
        // token tree drop cannot overflow the stack, while staying well within
        // regex-syntax's default group nesting limit (250).
        const MAX_ALTERNATES_DEPTH: usize = 100;
        if self.alternates_stack.len() >= MAX_ALTERNATES_DEPTH {
            return Err(self.error(ErrorKind::TooManyNestedAlternates));
        }
        self.alternate_left.push(match self.branches.last().and_then(|b| b.last()) {
            Some(Token::Literal('/') | Token::RecursivePrefix | Token::RecursiveZeroOrMore) => LeftContext::Separator,
            Some(_) => LeftContext::Component,
            None => self.alternate_left.last().copied().unwrap_or(LeftContext::Start),
        });
        self.alternates_stack.push(self.branches.len());
        self.branches.push(Tokens::default());
        Ok(())
    }

    fn pop_alternate(&mut self) -> Result<(), Error> {
        let Some(start) = self.alternates_stack.pop() else {
            return Err(self.error(ErrorKind::UnopenedAlternates));
        };
        self.alternate_left.pop();
        assert!(start <= self.branches.len());
        let alts = Token::Alternates(self.branches.drain(start..).collect());
        self.push_token(alts)?;
        Ok(())
    }

    fn push_token(&mut self, tok: Token) -> Result<(), Error> {
        if let Some(ref mut pat) = self.branches.last_mut() {
            pat.push(tok);
            return Ok(());
        }
        Err(self.error(ErrorKind::UnopenedAlternates))
    }

    fn pop_token(&mut self) -> Result<Token, Error> {
        if let Some(ref mut pat) = self.branches.last_mut() {
            return Ok(pat.pop().unwrap());
        }
        Err(self.error(ErrorKind::UnopenedAlternates))
    }

    fn have_tokens(&self) -> Result<bool, Error> {
        match self.branches.last() {
            None => Err(self.error(ErrorKind::UnopenedAlternates)),
            Some(pat) => Ok(!pat.is_empty()),
        }
    }

    fn parse_comma(&mut self) -> Result<(), Error> {
        // If we aren't inside a group alternation, then don't
        // treat commas specially. Otherwise, we need to start
        // a new alternate branch.
        if self.alternates_stack.is_empty() {
            self.push_token(Token::Literal(','))
        } else {
            self.branches.push(Tokens::default());
            Ok(())
        }
    }

    fn parse_backslash(&mut self) -> Result<(), Error> {
        if self.opts.backslash_escape {
            match self.bump() {
                None => Err(self.error(ErrorKind::DanglingEscape)),
                Some(c) => self.push_token(Token::Literal(c)),
            }
        } else if is_separator('\\') {
            // Normalize all patterns to use / as a separator.
            self.push_token(Token::Literal('/'))
        } else {
            self.push_token(Token::Literal('\\'))
        }
    }

    fn is_pattern_separator(&self, c: char) -> bool {
        is_separator(c) && (c != '\\' || !self.opts.backslash_escape)
    }

    fn parse_star(&mut self) -> Result<(), Error> {
        let prev = self.prev;
        if self.peek() != Some('*') {
            self.push_token(Token::ZeroOrMore)?;
            return Ok(());
        }
        assert!(self.bump() == Some('*'));
        if !self.have_tokens()? {
            let left = self.alternate_left.last().copied().unwrap_or(LeftContext::Start);
            match (left, self.peek()) {
                (LeftContext::Component, _) => {
                    self.push_token(Token::ZeroOrMore)?;
                    self.push_token(Token::ZeroOrMore)?;
                }
                (_, Some(c)) if self.is_pattern_separator(c) => {
                    self.bump();
                    self.push_token(Token::RecursivePrefix)?;
                }
                (LeftContext::Start, None) => {
                    self.push_token(Token::RecursivePrefix)?;
                }
                (LeftContext::Start | LeftContext::Separator, Some(',' | '}'))
                    if !self.alternates_stack.is_empty() =>
                {
                    self.push_token(Token::RecursiveBranchEnd)?;
                }
                _ => {
                    self.push_token(Token::ZeroOrMore)?;
                    self.push_token(Token::ZeroOrMore)?;
                }
            }
            return Ok(());
        }

        // A real branch delimiter leaves an empty branch, handled above.
        // A preceding escaped comma or brace is literal, not a separator.
        if !prev.is_some_and(|c| self.is_pattern_separator(c)) {
            self.push_token(Token::ZeroOrMore)?;
            self.push_token(Token::ZeroOrMore)?;
            return Ok(());
        }
        let is_suffix = match self.peek() {
            None => {
                assert!(self.bump().is_none());
                true
            }
            Some(',') | Some('}') if self.branches.len() >= 2 => true,
            Some(c) if self.is_pattern_separator(c) => {
                self.bump();
                false
            }
            _ => {
                self.push_token(Token::ZeroOrMore)?;
                self.push_token(Token::ZeroOrMore)?;
                return Ok(());
            }
        };
        match self.pop_token()? {
            Token::RecursivePrefix => {
                self.push_token(Token::RecursivePrefix)?;
                // In a branch, **/** still has a final wildcard whose
                // right boundary may be outside the closing brace.
                if is_suffix && !self.alternates_stack.is_empty() {
                    self.push_token(Token::RecursiveBranchEnd)?;
                }
            }
            Token::RecursiveZeroOrMore if is_suffix && !self.alternates_stack.is_empty() => {
                // As for **/** above, preserve the recursive part of
                // dir/**/** when a component continues outside the brace.
                self.push_token(Token::RecursiveZeroOrMore)?;
                self.push_token(Token::RecursiveBranchEnd)?;
            }
            Token::RecursiveSuffix => {
                self.push_token(Token::RecursiveSuffix)?;
            }
            _ => {
                if is_suffix {
                    self.push_token(Token::RecursiveSuffix)?;
                } else {
                    self.push_token(Token::RecursiveZeroOrMore)?;
                }
            }
        }
        Ok(())
    }

    fn parse_class(&mut self) -> Result<(), Error> {
        // Save parser state for potential rollback to literal '[' parsing.
        let saved_chars = self.chars.clone();
        let saved_prev = self.prev;
        let saved_cur = self.cur;

        let mut invalid_range = None;
        let mut ranges = vec![];
        let negated = match self.chars.peek() {
            Some(&'!') | Some(&'^') => {
                let bump = self.bump();
                assert!(bump == Some('!') || bump == Some('^'));
                true
            }
            _ => false,
        };
        let mut first = true;
        let mut in_range = false;
        loop {
            let Some(c) = self.bump() else {
                return if self.opts.allow_unclosed_class {
                    self.chars = saved_chars;
                    self.cur = saved_cur;
                    self.prev = saved_prev;
                    self.found_unclosed_class = true;

                    self.push_token(Token::Literal('['))
                } else {
                    Err(self.error(ErrorKind::UnclosedClass))
                };
            };
            let (c, escaped) = if c == '\\' && self.opts.backslash_escape {
                // At EOF, take the normal unclosed-class/fallback path.
                let Some(literal) = self.bump() else { continue };
                (literal, true)
            } else {
                (c, false)
            };
            match c {
                ']' if !escaped => {
                    if first {
                        ranges.push((']', ']'));
                    } else {
                        break;
                    }
                }
                '-' if !escaped => {
                    if first {
                        ranges.push(('-', '-'));
                    } else if in_range {
                        // invariant: in_range is only set when there is
                        // already at least one character seen.
                        let r = ranges.last_mut().unwrap();
                        r.1 = '-';
                        if r.1 < r.0 {
                            invalid_range.get_or_insert((r.0, r.1));
                        }
                        in_range = false;
                    } else {
                        assert!(!ranges.is_empty());
                        in_range = true;
                    }
                }
                // Check for POSIX character class syntax: [[:name:]]
                // We expand these directly into char ranges at parse
                // time so that Token::Class remains unchanged.
                '[' if !escaped && !in_range && self.peek() == Some(':') => {
                    if let Some(class_ranges) = self.try_parse_posix_class() {
                        ranges.extend(class_ranges);
                        in_range = false;
                    } else {
                        // Not a valid POSIX class, treat '[' as literal
                        ranges.push(('[', '['));
                        in_range = false;
                    }
                }
                c => {
                    if in_range {
                        // invariant: in_range is only set when there is
                        // already at least one character seen.
                        let r = ranges.last_mut().unwrap();
                        r.1 = c;
                        if r.1 < r.0 {
                            invalid_range.get_or_insert((r.0, r.1));
                        }
                    } else {
                        ranges.push((c, c));
                    }
                    in_range = false;
                }
            }
            if !self.opts.allow_unclosed_class
                && let Some((start, end)) = invalid_range
            {
                return Err(self.error(ErrorKind::InvalidRange(start, end)));
            }
            first = false;
        }
        if let Some((start, end)) = invalid_range {
            return Err(self.error(ErrorKind::InvalidRange(start, end)));
        }
        if in_range {
            // Means that the last character in the class was a '-', so add
            // it as a literal.
            ranges.push(('-', '-'));
        }
        self.push_token(Token::Class { negated, ranges })
    }

    /// Try to parse a POSIX character class like `[:space:]` inside a
    /// bracket expression. Called when we've just consumed `[` and peeked
    /// `:`. Returns the equivalent ASCII char ranges on success, or `None`
    /// for unknown names or malformed syntax. Malformed syntax restores the
    /// parser state. An unknown, syntactically valid name is still consumed
    /// for compatibility and the caller treats its opening `[` as literal.
    fn try_parse_posix_class(&mut self) -> Option<&'static [(char, char)]> {
        let saved_chars = self.chars.clone();
        let saved_prev = self.prev;
        let saved_cur = self.cur;

        // Consume the ':'
        if self.bump() != Some(':') {
            self.chars = saved_chars;
            self.prev = saved_prev;
            self.cur = saved_cur;
            return None;
        }

        // Collect the class name (only lowercase ascii)
        let mut name = String::new();
        loop {
            match self.bump() {
                Some(':') if self.peek() == Some(']') => {
                    self.bump(); // consume ']'
                    return posix_class_ranges(&name);
                }
                Some(c) if c.is_ascii_lowercase() && name.len() < 8 => {
                    name.push(c);
                }
                _ => {
                    // Not a valid POSIX class, restore state
                    self.chars = saved_chars;
                    self.prev = saved_prev;
                    self.cur = saved_cur;
                    return None;
                }
            }
        }
    }

    fn bump(&mut self) -> Option<char> {
        self.prev = self.cur;
        self.cur = self.chars.next();
        self.cur
    }

    fn peek(&mut self) -> Option<char> {
        self.chars.peek().copied()
    }
}

/// Returns the ASCII char ranges for a POSIX character class name.
/// All definitions are ASCII-only to avoid locale-dependent behavior.
fn posix_class_ranges(name: &str) -> Option<&'static [(char, char)]> {
    Some(match name {
        "alnum" => &[('0', '9'), ('A', 'Z'), ('a', 'z')],
        "alpha" => &[('A', 'Z'), ('a', 'z')],
        "blank" => &[('\t', '\t'), (' ', ' ')],
        "cntrl" => &[('\x00', '\x1f'), ('\x7f', '\x7f')],
        "digit" => &[('0', '9')],
        "graph" => &[('!', '~')],
        "lower" => &[('a', 'z')],
        "print" => &[(' ', '~')],
        "punct" => &[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
        "space" => &[('\t', '\r'), (' ', ' ')],
        "upper" => &[('A', 'Z')],
        "xdigit" => &[('0', '9'), ('A', 'F'), ('a', 'f')],
        _ => return None,
    })
}

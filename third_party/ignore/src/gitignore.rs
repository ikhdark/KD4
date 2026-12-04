/*!
The gitignore module provides a way to match globs from a gitignore file
against file paths.

This module does not run the `git` command. It implements Git-style patterns
using globset, including the globset brace-alternation extension. Rule files
use UTF-8; invalid UTF-8 lines are skipped with an error, and embedded NULs
are not Git's byte-oriented end-of-pattern marker. For compatibility with
existing ripgrep behavior, a backslash-escaped trailing slash is accepted as
a directory marker even though Git does not match that spelling.

By default there is no file-size or read-time limit. A walker can supply an
[`IgnoreFileReader`] for bounded reads and cancellation.
*/

use std::{
    fs::File,
    io::{self, BufRead, BufReader, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};

use {
    globset::{Candidate, GlobBuilder, GlobSet, GlobSetBuilder},
    regex_automata::util::pool::Pool,
};

use crate::{
    Error, Match, PartialErrorBuilder,
    pathutil::{is_file_name, strip_prefix},
};

/// Glob represents a single glob in a gitignore file.
///
/// This is used to report information about the highest precedent glob that
/// matched in one or more gitignore files.
#[derive(Clone, Debug)]
pub struct Glob {
    /// The file path that this glob was extracted from.
    from: Option<Arc<Path>>,
    /// The original glob string.
    original: String,
    /// The actual glob string used to convert to a regex.
    actual: String,
    /// Whether this is a whitelisted glob or not.
    is_whitelist: bool,
    /// Whether this glob should only match directories or not.
    is_only_dir: bool,
}

impl Glob {
    /// Returns the file path that defined this glob.
    pub fn from(&self) -> Option<&Path> {
        self.from.as_deref()
    }

    /// The original glob as it was defined in a gitignore file.
    pub fn original(&self) -> &str {
        &self.original
    }

    /// The actual glob that was compiled to respect gitignore
    /// semantics.
    pub fn actual(&self) -> &str {
        &self.actual
    }

    /// Whether this was a whitelisted glob or not.
    pub fn is_whitelist(&self) -> bool {
        self.is_whitelist
    }

    /// Whether this glob must match a directory or not.
    pub fn is_only_dir(&self) -> bool {
        self.is_only_dir
    }

    /// Returns true if and only if this glob has a `**/` prefix.
    fn has_doublestar_prefix(&self) -> bool {
        self.actual.starts_with("**/") || self.actual == "**"
    }
}

/// Gitignore is a matcher for the globs in one or more gitignore files
/// in the same directory.
#[derive(Clone, Debug)]
pub struct Gitignore {
    set: GlobSet,
    root: PathBuf,
    globs: Vec<Glob>,
    num_ignores: u64,
    num_whitelists: u64,
    matches: Option<Arc<Pool<Vec<usize>>>>,
}

impl Gitignore {
    /// Creates a new gitignore matcher from the gitignore file path given.
    ///
    /// If it's desirable to include multiple gitignore files in a single
    /// matcher, or read gitignore globs from a different source, then
    /// use `GitignoreBuilder`.
    ///
    /// This always returns a valid matcher, even if it's empty. In particular,
    /// a Gitignore file can be partially valid, e.g., when one glob is invalid
    /// but the rest aren't.
    ///
    /// Note that I/O errors are ignored. For more granular control over
    /// errors, use `GitignoreBuilder`.
    pub fn new<P: AsRef<Path>>(
        gitignore_path: P,
    ) -> (Gitignore, Option<Error>) {
        let path = gitignore_path.as_ref();
        let parent = path.parent().unwrap_or(Path::new("/"));
        let mut builder = GitignoreBuilder::new(parent);
        let mut errs = PartialErrorBuilder::default();
        errs.maybe_push_ignore_io(builder.add(path));
        match builder.build() {
            Ok(gi) => (gi, errs.into_error_option()),
            Err(err) => {
                errs.push(err);
                (Gitignore::empty(), errs.into_error_option())
            }
        }
    }

    /// Creates a new gitignore matcher from the global ignore file, if one
    /// exists.
    ///
    /// The global config file path is specified by git's `core.excludesFile`
    /// config option.
    ///
    /// # Behavior
    ///
    /// This routine does its best to discover any global git exclude files.
    /// This will try to parse out the `excludesFile` config option in your
    /// global git configuration, if necessary.
    ///
    /// The specific things this routine tries (which are subject to change
    /// based on how git behaves) are:
    ///
    ///
    ///
    /// Git's config file location is `$HOME/.gitconfig`. If `$HOME/.gitconfig`
    /// does not exist or does not specify `core.excludesFile`, then
    /// `$XDG_CONFIG_HOME/git/ignore` is read. If `$XDG_CONFIG_HOME` is not
    /// set or is empty, then `$HOME/.config/git/ignore` is used instead.
    pub fn global() -> (Gitignore, Option<Error>) {
        match std::env::current_dir() {
            Ok(cwd) => GitignoreBuilder::new(cwd).build_global(),
            Err(err) => (Gitignore::empty(), Some(err.into())),
        }
    }

    /// Creates a new empty gitignore matcher that never matches anything.
    ///
    /// Its path is empty.
    pub fn empty() -> Gitignore {
        Gitignore::empty_with_root(PathBuf::from(""))
    }

    /// Creates a new empty gitignore matcher with the given root that never
    /// matches anything.
    fn empty_with_root(root: PathBuf) -> Gitignore {
        Gitignore {
            set: GlobSet::empty(),
            root,
            globs: vec![],
            num_ignores: 0,
            num_whitelists: 0,
            matches: None,
        }
    }

    /// Returns the directory containing this gitignore matcher.
    ///
    /// All matches are done relative to this path.
    pub fn path(&self) -> &Path {
        &*self.root
    }

    /// Returns true if and only if this gitignore has zero globs, and
    /// therefore never matches any file path.
    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Returns the total number of globs, which should be equivalent to
    /// `num_ignores + num_whitelists`.
    pub fn len(&self) -> usize {
        self.set.len()
    }

    /// Returns the total number of ignore globs.
    pub fn num_ignores(&self) -> u64 {
        self.num_ignores
    }

    /// Returns the total number of whitelisted globs.
    pub fn num_whitelists(&self) -> u64 {
        self.num_whitelists
    }

    /// Returns whether the given path (file or directory) matched a pattern in
    /// this gitignore matcher.
    ///
    /// `is_dir` should be true if the path refers to a directory and false
    /// otherwise.
    ///
    /// The given path is matched relative to the path given when building
    /// the matcher. Specifically, before matching `path`, its prefix (as
    /// determined by a common suffix of the directory containing this
    /// gitignore) is stripped. If there is no common suffix/prefix overlap,
    /// then `path` is assumed to be relative to this matcher.
    pub fn matched<P: AsRef<Path>>(
        &self,
        path: P,
        is_dir: bool,
    ) -> Match<&Glob> {
        if self.is_empty() {
            return Match::None;
        }
        let path = path.as_ref();
        let stripped = self.strip(path);
        // Keep the directory name when stripping would consume the entire
        // path. Otherwise an unanchored glob cannot match the root itself.
        let candidate =
            if stripped.as_os_str().is_empty() { path } else { stripped };
        self.matched_stripped(candidate, is_dir)
    }

    /// Returns whether the given path (file or directory, and expected to be
    /// under the root) or any of its parent directories (up to the root)
    /// matched a pattern in this gitignore matcher.
    ///
    /// NOTE: This method is more expensive than walking the directory hierarchy
    /// top-to-bottom and matching the entries. But, is easier to use in cases
    /// when a list of paths are available without a hierarchy.
    ///
    /// NOTE: Unlike `git check-ignore`, a whitelist (negation) match on the
    /// path itself is returned immediately, even when an ancestor directory is
    /// ignored by the same matcher. Git never re-includes a path under an
    /// excluded directory that way, so callers that need git's directory-skip
    /// semantics should walk top-to-bottom instead of relying on this method.
    ///
    /// `is_dir` should be true if the path refers to a directory and false
    /// otherwise.
    ///
    /// The given path is matched relative to the path given when building
    /// the matcher. Specifically, before matching `path`, its prefix (as
    /// determined by a common suffix of the directory containing this
    /// gitignore) is stripped. If there is no common suffix/prefix overlap,
    /// then `path` is assumed to be relative to this matcher.
    ///
    /// # Panics
    ///
    /// This method panics if the given file path is not under the root path
    /// of this matcher.
    pub fn matched_path_or_any_parents<P: AsRef<Path>>(
        &self,
        path: P,
        is_dir: bool,
    ) -> Match<&Glob> {
        if self.is_empty() {
            return Match::None;
        }
        let mut path = self.strip(path.as_ref());
        assert!(!path.has_root(), "path is expected to be under the root");

        match self.matched_stripped(path, is_dir) {
            Match::None => (), // walk up
            a_match => return a_match,
        }
        while let Some(parent) = path.parent() {
            match self.matched_stripped(parent, /* is_dir */ true) {
                Match::None => path = parent, // walk up
                a_match => return a_match,
            }
        }
        Match::None
    }

    /// Like matched, but takes a path that has already been stripped.
    fn matched_stripped<P: AsRef<Path>>(
        &self,
        path: P,
        is_dir: bool,
    ) -> Match<&Glob> {
        if self.is_empty() {
            return Match::None;
        }
        let path = path.as_ref();
        let mut matches = self.matches.as_ref().unwrap().get();
        let candidate = Candidate::new(path);
        self.set.matches_candidate_into(&candidate, &mut *matches);
        for &i in matches.iter().rev() {
            let glob = &self.globs[i];
            if !glob.is_only_dir() || is_dir {
                return if glob.is_whitelist() {
                    Match::Whitelist(glob)
                } else {
                    Match::Ignore(glob)
                };
            }
        }
        Match::None
    }

    /// Strips the given path such that it's suitable for matching with this
    /// gitignore matcher.
    fn strip<'a, P: 'a + AsRef<Path> + ?Sized>(
        &'a self,
        path: &'a P,
    ) -> &'a Path {
        let mut path = path.as_ref();
        // A leading ./ is completely superfluous. We also strip it from
        // our gitignore root path, so we need to strip it from our candidate
        // path too.
        if let Some(p) = strip_prefix("./", path) {
            path = p;
        }
        // Strip any common prefix between the candidate path and the root
        // of the gitignore, to make sure we get relative matching right.
        // BUT, a file name might not have any directory components to it,
        // in which case, we don't want to accidentally strip any part of the
        // file name.
        //
        // As an additional special case, if the root is just `.`, then we
        // shouldn't try to strip anything, e.g., when path begins with a `.`.
        if self.root != Path::new(".") && !is_file_name(path) {
            if let Some(p) = strip_prefix(&self.root, path) {
                path = p;
                // If we're left with a leading slash, get rid of it.
                if let Some(p) = strip_prefix("/", path) {
                    path = p;
                }
            }
        }
        path
    }
}

fn trim_trailing_unescaped_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut last_space = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return line;
                }
                i += 2;
                last_space = None;
            }
            b' ' => {
                if last_space.is_none() {
                    last_space = Some(i);
                }
                i += 1;
            }
            _ => {
                last_space = None;
                i += 1;
            }
        }
    }
    &line[..last_space.unwrap_or(line.len())]
}

/// Supplies bounded filesystem reads and cancellation for an ignore walk.
pub trait IgnoreFileReader: Send + Sync + std::fmt::Debug {
    /// Read a supported file completely. A missing optional source must be
    /// reported as `NotFound`; any other error stops ignore preprocessing.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    /// Recheck cancellation before reading and while parsing rules. Returning
    /// an error discards the rules from the canceled file.
    fn check(&self) -> io::Result<()>;
}

fn check_reader(path: &Path, reader: Option<&dyn IgnoreFileReader>) -> Result<(), Error> {
    if let Some(reader) = reader {
        reader.check().map_err(|err| Error::ignore_reader_failure(err).with_path(path))?;
    }
    Ok(())
}

fn read_custom(path: &Path, reader: &dyn IgnoreFileReader) -> Result<Vec<u8>, Error> {
    check_reader(path, Some(reader))?;
    let bytes = reader.read(path).map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            Error::Io(err)
        } else {
            Error::ignore_reader_failure(err)
        }
        .with_path(path)
    })?;
    check_reader(path, Some(reader))?;
    Ok(bytes)
}

pub(crate) fn open_ignore_reader(
    path: &Path,
    reader: Option<&dyn IgnoreFileReader>,
) -> Result<Box<dyn BufRead>, Error> {
    match reader {
        Some(reader) => Ok(Box::new(io::Cursor::new(read_custom(path, reader)?))),
        None => File::open(path)
            .map(|file| Box::new(BufReader::new(file)) as Box<dyn BufRead>)
            .map_err(|err| Error::Io(err).with_path(path)),
    }
}

// On Windows, holding a handle opened without delete sharing pins the
// final component while a path-based custom reader opens it. The default
// reader uses this same handle. Never open the target of a .gitignore link.
#[cfg(windows)]
fn open_worktree_gitignore(path: &Path) -> io::Result<Option<File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    Ok((meta.is_file()
        && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        .then_some(file))
}

#[cfg(not(windows))]
fn open_worktree_gitignore(path: &Path) -> io::Result<Option<File>> {
    if !path.symlink_metadata()?.is_file() {
        return Ok(None);
    }
    File::open(path).map(Some)
}

/// Builds a matcher for a single set of globs from a .gitignore file.
#[derive(Clone, Debug)]
pub struct GitignoreBuilder {
    builder: GlobSetBuilder,
    root: PathBuf,
    globs: Vec<Glob>,
    case_insensitive: bool,
    allow_unclosed_class: bool,
    reader: Option<Arc<dyn IgnoreFileReader>>,
}

impl GitignoreBuilder {
    /// Create a new builder for a gitignore file.
    ///
    /// The path given should be the path at which the globs for this gitignore
    /// file should be matched. Note that paths are always matched relative
    /// to the root path given here. Generally, the root path should correspond
    /// to the *directory* containing a `.gitignore` file.
    pub fn new<P: AsRef<Path>>(root: P) -> GitignoreBuilder {
        let root = root.as_ref();
        GitignoreBuilder {
            builder: GlobSetBuilder::new(),
            root: strip_prefix("./", root).unwrap_or(root).to_path_buf(),
            globs: vec![],
            case_insensitive: false,
            allow_unclosed_class: false,
            reader: None,
        }
    }

    /// Builds a new matcher from the globs added so far.
    ///
    /// Once a matcher is built, no new globs can be added to it.
    pub fn build(&self) -> Result<Gitignore, Error> {
        if self.globs.is_empty() {
            return Ok(Gitignore::empty_with_root(self.root.clone()));
        }
        let nignore = self.globs.iter().filter(|g| !g.is_whitelist()).count();
        let nwhite = self.globs.iter().filter(|g| g.is_whitelist()).count();
        let set = self
            .builder
            .build()
            .map_err(|err| Error::Glob { glob: None, err: err.to_string() })?;
        Ok(Gitignore {
            set,
            root: self.root.clone(),
            globs: self.globs.clone(),
            num_ignores: nignore as u64,
            num_whitelists: nwhite as u64,
            matches: Some(Arc::new(
                Pool::with_available_parallelism_capacity(|| vec![]),
            )),
        })
    }

    /// Build a global gitignore matcher using the configuration in this
    /// builder.
    ///
    /// This consumes ownership of the builder unlike `build` because it
    /// must mutate the builder to add the global gitignore globs.
    ///
    /// The rule file's location is derived from Git's global configuration.
    /// Anchored patterns still use the root given to the constructor, not the
    /// root of each repository.
    pub fn build_global(mut self) -> (Gitignore, Option<Error>) {
        match GitConfigPaths::from_env().excludes_path(self.reader.as_deref()) {
            Err(err) => (Gitignore::empty(), Some(err)),
            Ok(None) => (Gitignore::empty(), None),
            Ok(Some(path)) => {
                if path.as_os_str().is_empty() || (self.reader.is_none() && !path.is_file()) {
                    (Gitignore::empty(), None)
                } else {
                    let mut errs = PartialErrorBuilder::default();
                    let err = self.add(path);
                    if err.as_ref().is_some_and(Error::is_ignore_reader_failure) {
                        return (Gitignore::empty(), err);
                    }
                    errs.maybe_push_ignore_io(err);
                    match self.build() {
                        Ok(gi) => (gi, errs.into_error_option()),
                        Err(err) => {
                            errs.push(err);
                            (Gitignore::empty(), errs.into_error_option())
                        }
                    }
                }
            }
        }
    }

    /// Add each glob from the file path given.
    ///
    /// The file given should be formatted as a `gitignore` file.
    ///
    /// Note that partial errors can be returned. For example, if there was
    /// a problem adding one glob, an error for that will be returned, but
    /// all other valid globs will still be added.
    pub fn add<P: AsRef<Path>>(&mut self, path: P) -> Option<Error> {
        let path = path.as_ref();
        self.add_file(path, false)
    }

    pub(crate) fn add_worktree_gitignore(&mut self, path: &Path) -> Option<Error> {
        self.add_file(path, true)
    }

    fn add_file(&mut self, path: &Path, worktree_gitignore: bool) -> Option<Error> {
        let reader = self.reader.as_deref();
        let rdr = if worktree_gitignore {
            if let Err(err) = check_reader(path, reader) {
                return Some(err);
            }
            match open_worktree_gitignore(path) {
                Ok(Some(file)) => match reader {
                    Some(reader) => read_custom(path, reader)
                        .map(|bytes| Box::new(io::Cursor::new(bytes)) as Box<dyn BufRead>),
                    None => Ok(Box::new(BufReader::new(file)) as Box<dyn BufRead>),
                },
                Ok(None) => return None,
                Err(err) if reader.is_some() && err.kind() != ErrorKind::NotFound => {
                    Err(Error::ignore_reader_failure(err).with_path(path))
                }
                Err(err) => Err(Error::Io(err).with_path(path)),
            }
        } else {
            open_ignore_reader(path, reader)
        };
        let rdr = match rdr {
            Err(err) => return Some(err),
            Ok(rdr) => rdr,
        };
        log::debug!("opened gitignore file: {}", path.display());
        let mut errs = PartialErrorBuilder::default();
        let mut staged = vec![];
        let from: Arc<Path> = Arc::from(path);
        for (i, line) in rdr.lines().enumerate() {
            if let Err(err) = check_reader(path, reader) {
                errs.push(err);
                return errs.into_error_option();
            }
            let lineno = (i + 1) as u64;
            let line = match line {
                Ok(line) => line,
                Err(err) => {
                    let kind = err.kind();
                    errs.push(Error::Io(err).tagged(path, lineno));
                    if kind == ErrorKind::InvalidData {
                        continue;
                    }
                    break;
                }
            };

            // Match Git's handling of .gitignore files that begin with the Unicode BOM
            const UTF8_BOM: &str = "\u{feff}";
            let line =
                if i == 0 { line.strip_prefix(UTF8_BOM).unwrap_or(&line) } else { &line };

            match self.parse_line(Some(from.clone()), line) {
                Ok(Some((glob, parsed))) if reader.is_some() => staged.push((glob, parsed)),
                Ok(Some((glob, parsed))) => {
                    self.builder.add(parsed);
                    self.globs.push(glob);
                }
                Ok(None) => {}
                Err(err) => errs.push(err.tagged(path, lineno)),
            }
        }
        if let Err(err) = check_reader(path, reader) {
            errs.push(err);
            return errs.into_error_option();
        }
        for (glob, parsed) in staged {
            self.builder.add(parsed);
            self.globs.push(glob);
        }
        errs.into_error_option()
    }

    pub(crate) fn set_reader(&mut self, reader: Option<Arc<dyn IgnoreFileReader>>) {
        self.reader = reader;
    }

    /// Add each glob line from the string given.
    ///
    /// If this string came from a particular `gitignore` file, then its path
    /// should be provided here.
    ///
    /// The string given should be formatted as a `gitignore` file.
    #[cfg(test)]
    fn add_str(
        &mut self,
        from: Option<PathBuf>,
        gitignore: &str,
    ) -> Result<&mut GitignoreBuilder, Error> {
        for line in gitignore.lines() {
            self.add_line(from.clone(), line)?;
        }
        Ok(self)
    }

    /// Add a line from a gitignore file to this builder.
    ///
    /// If this line came from a particular `gitignore` file, then its path
    /// should be provided here.
    ///
    /// If the line could not be parsed as a glob, then an error is returned.
    pub fn add_line(
        &mut self,
        from: Option<PathBuf>,
        line: &str,
    ) -> Result<&mut GitignoreBuilder, Error> {
        if let Some((glob, parsed)) = self.parse_line(from.map(Arc::from), line)? {
            self.builder.add(parsed);
            self.globs.push(glob);
        }
        Ok(self)
    }

    fn parse_line(
        &self,
        from: Option<Arc<Path>>,
        mut line: &str,
    ) -> Result<Option<(Glob, globset::Glob)>, Error> {
        if line.starts_with("#") {
            return Ok(None);
        }
        line = trim_trailing_unescaped_spaces(line);
        if line.is_empty() {
            return Ok(None);
        }
        let mut glob = Glob {
            from,
            original: line.to_string(),
            actual: String::new(),
            is_whitelist: false,
            is_only_dir: false,
        };
        let mut is_absolute = false;
        if line.starts_with("\\!") || line.starts_with("\\#") {
            line = &line[1..];
            is_absolute = line.chars().nth(0) == Some('/');
        } else {
            if line.starts_with("!") {
                glob.is_whitelist = true;
                line = &line[1..];
            }
            if line.starts_with("/") {
                // `man gitignore` says that if a glob starts with a slash,
                // then the glob can only match the beginning of a path
                // (relative to the location of gitignore). We achieve this by
                // simply banning wildcards from matching /.
                line = &line[1..];
                is_absolute = true;
            }
        }
        // If it ends with a slash, then this should only match directories,
        // but the slash should otherwise not be used while globbing.
        if let Some(without_slash) = line.strip_suffix('/') {
            glob.is_only_dir = true;
            line = without_slash;
            // Keep complete escaped backslash pairs. Only an odd final
            // backslash escaped the slash (see ripgrep issue #2236).
            let backslashes = line.as_bytes().iter().rev().take_while(|&&b| b == b'\\').count();
            if backslashes % 2 != 0 {
                line = &line[..line.len() - 1];
            }
        }
        // Markers with no remaining pattern are no-ops, including "//"
        // and "!//". An empty glob must not match a synthetic root.
        if line.is_empty() {
            return Ok(None);
        }
        glob.actual = line.to_string();
        // If there is a literal slash, then this is a glob that must match the
        // entire path name. Otherwise, we should let it match anywhere, so use
        // a **/ prefix.
        if !is_absolute && !line.chars().any(|c| c == '/') {
            // ... but only if we don't already have a **/ prefix.
            if !glob.has_doublestar_prefix() {
                glob.actual = format!("**/{}", glob.actual);
            }
        }
        // If the glob ends with `/**`, then we should only match everything
        // inside a directory, but not the directory itself. Standard globs
        // will match the directory. So we add `/*` to force the issue.
        if glob.actual.ends_with("/**") {
            glob.actual = format!("{}/*", glob.actual);
        }
        let parsed = GlobBuilder::new(&glob.actual)
            .literal_separator(true)
            .case_insensitive(self.case_insensitive)
            .backslash_escape(true)
            .allow_unclosed_class(self.allow_unclosed_class)
            .build()
            .map_err(|err| Error::Glob {
                glob: Some(glob.original.clone()),
                err: err.kind().to_string(),
            })?;
        Ok(Some((glob, parsed)))
    }

    /// Toggle whether the globs should be matched case insensitively or not.
    ///
    /// When this option is changed, only globs added after the change will be
    /// affected.
    ///
    /// This is disabled by default.
    pub fn case_insensitive(
        &mut self,
        yes: bool,
    ) -> Result<&mut GitignoreBuilder, Error> {
        // TODO: This should not return a `Result`. Fix this in the next semver
        // release.
        self.case_insensitive = yes;
        Ok(self)
    }

    /// Toggle whether unclosed character classes are allowed. When allowed,
    /// a `[` without a matching `]` is treated literally instead of resulting
    /// in a parse error.
    ///
    /// For example, if this is set then the glob `[abc` will be treated as the
    /// literal string `[abc` instead of returning an error.
    ///
    /// By default, this is false: Git does not match unclosed character
    /// classes. Enable it only for callers that require the literal fallback.
    pub fn allow_unclosed_class(
        &mut self,
        yes: bool,
    ) -> &mut GitignoreBuilder {
        self.allow_unclosed_class = yes;
        self
    }
}

/// Return the file path of the current environment's global gitignore file.
///
/// The file path returned may not exist. Global and system config discovery
/// supports unconditional includes, but does not evaluate repository-specific
/// `includeIf` settings or Git's install-prefix system-config lookup. Set
/// `GIT_CONFIG_SYSTEM` if the installation uses a different system path.
pub fn gitconfig_excludes_path() -> Option<PathBuf> {
    GitConfigPaths::from_env().excludes_path(None).ok().flatten()
}

/// Config routing reflects Git's global/system source precedence. Discovery
/// intentionally uses the environment/home rather than running Git.
struct GitConfigPaths {
    system: Option<PathBuf>,
    global: Vec<PathBuf>,
    default_excludes: Option<PathBuf>,
}

impl GitConfigPaths {
    fn from_env() -> GitConfigPaths {
        Self::from_values(
            home_dir(),
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            std::env::var_os("GIT_CONFIG_GLOBAL").map(PathBuf::from),
            std::env::var_os("GIT_CONFIG_SYSTEM").map(PathBuf::from),
            std::env::var("GIT_CONFIG_NOSYSTEM").ok().as_deref(),
        )
    }

    fn from_values(
        home: Option<PathBuf>,
        xdg: Option<PathBuf>,
        global_override: Option<PathBuf>,
        system_override: Option<PathBuf>,
        no_system: Option<&str>,
    ) -> GitConfigPaths {
        let xdg_git = xdg.filter(|p| !p.as_os_str().is_empty())
            .or_else(|| home.as_ref().map(|p| p.join(".config")))
            .map(|x| x.join("git"));
        let global = match global_override {
            Some(path) => vec![path],
            None => {
                let mut paths = vec![];
                if let Some(home) = home {
                    paths.push(home.join(".gitconfig"));
                }
                if let Some(ref xdg_git) = xdg_git {
                    paths.push(xdg_git.join("config"));
                }
                paths
            }
        };
        let system = (!no_system.is_some_and(git_bool))
            .then(|| system_override.unwrap_or_else(|| PathBuf::from("/etc/gitconfig")));
        GitConfigPaths {
            system,
            global,
            default_excludes: xdg_git.map(|dir| dir.join("ignore")),
        }
    }

    fn excludes_path(&self, reader: Option<&dyn IgnoreFileReader>) -> Result<Option<PathBuf>, Error> {
        for path in self.global.iter().chain(self.system.iter()) {
            if let Some(excludes) = config_excludes_at(path, reader, 0)? {
                return Ok(Some(excludes));
            }
        }
        Ok(self.default_excludes.clone())
    }
}

fn git_bool(value: &str) -> bool {
    if ["true", "yes", "on"].iter().any(|s| value.eq_ignore_ascii_case(s)) {
        return true;
    }
    // Git also accepts signed base-0 integers and size suffixes. The sign
    // and suffix do not affect whether the value is zero.
    let value = value.strip_prefix(['+', '-']).unwrap_or(value);
    let value = value.strip_suffix(['k', 'K', 'm', 'M', 'g', 'G']).unwrap_or(value);
    let (digits, radix) = if let Some(hex) = value.strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (hex, 16)
    } else if value.starts_with('0') {
        (value, 8)
    } else {
        (value, 10)
    };
    u64::from_str_radix(digits, radix).is_ok_and(|number| number != 0)
}

fn config_excludes_at(
    path: &Path,
    reader: Option<&dyn IgnoreFileReader>,
    depth: usize,
) -> Result<Option<PathBuf>, Error> {
    // Git caps its include nesting at ten. In this best-effort global
    // discovery, skip further includes rather than abort on malformed config.
    if depth > 10 || path.as_os_str().is_empty() {
        return Ok(None);
    }
    let data = match reader {
        Some(reader) => match read_custom(path, reader) {
            Ok(data) => data,
            Err(err) if err.is_ignore_reader_failure() => return Err(err),
            Err(_) => return Ok(None),
        },
        None => match std::fs::read(path) {
            Ok(data) => data,
            Err(_) => return Ok(None),
        },
    };
    let mut excludes = None;
    for (setting, value) in config_settings(&data) {
        check_reader(path, reader)?;
        match setting {
            ConfigSetting::Excludes => excludes = Some(PathBuf::from(expand_tilde(&value))),
            ConfigSetting::Include if !value.is_empty() => {
                let include = path.parent().unwrap_or_else(|| Path::new(""))
                    .join(expand_tilde(&value));
                if let Some(included) = config_excludes_at(&include, reader, depth + 1)? {
                    excludes = Some(included);
                }
            }
            ConfigSetting::Include => {}
        }
    }
    check_reader(path, reader)?;
    Ok(excludes)
}

#[derive(Clone, Copy)]
enum ConfigSetting {
    Excludes,
    Include,
}

fn config_settings(data: &[u8]) -> impl Iterator<Item = (ConfigSetting, String)> {
    let mut section = None;
    // Git treats one leading UTF-8 BOM as the file signature.
    let mut input = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data).iter().copied();
    std::iter::from_fn(move || loop {
        let mut line = vec![];
        let mut quoted = false;
        let mut comment = false;
        loop {
            let Some(byte) = input.next() else {
                if line.is_empty() {
                    return None;
                }
                break;
            };
            if byte == b'\n' {
                break;
            }
            if !quoted && matches!(byte, b'#' | b';') {
                comment = true;
            }
            if comment {
                continue;
            }
            if byte == b'"' {
                quoted = !quoted;
            }
            if byte == b'\\' {
                match input.next() {
                    Some(b'\n') => continue,
                    Some(b'\r') => {
                        if let Some(next) = input.next() {
                            if next == b'\n' {
                                continue;
                            }
                            line.extend_from_slice(&[byte, b'\r', next]);
                            continue;
                        }
                        line.extend_from_slice(&[byte, b'\r']);
                        break;
                    }
                    Some(next) => {
                        line.extend_from_slice(&[byte, next]);
                        continue;
                    }
                    None => {}
                }
            }
            line.push(byte);
        }
        let mut line = line.trim_ascii();
        if let Some(header) = line.strip_prefix(b"[") {
            let Some(close) = header.iter().position(|b| *b == b']') else {
                section = None;
                continue;
            };
            let name = &header[..close];
            section = if name.eq_ignore_ascii_case(b"core") {
                Some(ConfigSetting::Excludes)
            } else if name.eq_ignore_ascii_case(b"include") {
                Some(ConfigSetting::Include)
            } else {
                None
            };
            line = header[close + 1..].trim_ascii_start();
        }
        if let Some(setting) = section
            && let Some(equals) = line.iter().position(|b| *b == b'=')
        {
            let key = line[..equals].trim_ascii_end();
            let expected: &[u8] = match setting {
                ConfigSetting::Excludes => b"excludesfile",
                ConfigSetting::Include => b"path",
            };
            if key.eq_ignore_ascii_case(expected)
                && let Some(value) = config_value(&line[equals + 1..])
            {
                return Some((setting, value));
            }
        }
    })
}

fn config_value(input: &[u8]) -> Option<String> {
    let mut value = vec![];
    let mut bytes = input.trim_ascii_start().iter().copied();
    let mut quoted = false;
    let mut trailing = 0;
    while let Some(byte) = bytes.next() {
        let preserved = match byte {
            b'"' => {
                quoted = !quoted;
                trailing = 0;
                continue;
            }
            b'\\' => match bytes.next()? {
                b'"' => b'"',
                b'\\' => b'\\',
                b'n' => b'\n',
                b't' => b'\t',
                b'b' => 8,
                _ => return None,
            },
            b' ' | b'\t' if !quoted => {
                value.push(byte);
                trailing += 1;
                continue;
            }
            b'\0' => return None,
            _ => byte,
        };
        value.push(preserved);
        trailing = 0;
    }
    if quoted {
        return None;
    }
    value.truncate(value.len() - trailing);
    String::from_utf8(value).ok()
}

#[cfg(test)]
fn parse_excludes_file(data: &[u8]) -> Option<PathBuf> {
    config_settings(data).filter_map(|(setting, value)| match setting {
        ConfigSetting::Excludes => Some(PathBuf::from(expand_tilde(&value))),
        ConfigSetting::Include => None,
    }).last()
}

/// Expands a leading ~ in file paths to the value of $HOME.
///
/// Like git, only a ~ at the start of the path is expanded, so paths like
/// `C:/PROGRA~1/foo` are kept as is. The `~user` form is not supported.
fn expand_tilde(path: &str) -> String {
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_string();
    };
    if !rest.is_empty() && !rest.starts_with(std::path::is_separator) {
        return path.to_string();
    }
    let home = match home_dir() {
        None => return path.to_string(),
        Some(home) => home.to_string_lossy().into_owned(),
    };
    format!("{home}{rest}")
}

/// Returns the location of the user's home directory.
fn home_dir() -> Option<PathBuf> {
    // We're fine with using std::env::home_dir for now. Its bugs are, IMO,
    // pretty minor corner cases.
    #![allow(deprecated)]
    std::env::home_dir()
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, path::{Path, PathBuf}};

    use super::{Gitignore, GitignoreBuilder};
    use crate::tests::TempDir;

    fn gi_from_str<P: AsRef<Path>>(root: P, s: &str) -> Gitignore {
        let mut builder = GitignoreBuilder::new(root);
        builder.add_str(None, s).unwrap();
        builder.build().unwrap()
    }

    #[test]
    fn gitignore_single_bom_and_shared_provenance() {
        let td = TempDir::new().unwrap();
        let path = td.path().join(".gitignore");
        for (patterns, ordinary, prefix) in [
            ("name\nsecond", true, false),
            ("\u{feff}name\nsecond", true, false),
            ("\u{feff}\u{feff}name\nsecond", false, true),
        ] {
            std::fs::write(&path, patterns).unwrap();
            let mut builder = GitignoreBuilder::new(td.path());
            assert!(builder.add(&path).is_none());
            let gi = builder.build().unwrap();
            assert_eq!(gi.matched("name", false).is_ignore(), ordinary);
            assert_eq!(gi.matched("\u{feff}name", false).is_ignore(), prefix);
            assert_eq!(gi.globs[0].from(), Some(path.as_path()));
            assert!(std::sync::Arc::ptr_eq(
                gi.globs[0].from.as_ref().unwrap(),
                gi.globs[1].from.as_ref().unwrap(),
            ));
        }
    }

    #[test]
    fn directory_markers_keep_complete_escape_pairs() {
        for (line, actual) in [
            (r"name\/", r"**/name"),
            (r"name\\/", r"**/name\\"),
            (r"name\\\/", r"**/name\\"),
            (r"name\\\\/", r"**/name\\\\"),
        ] {
            let gi = gi_from_str("", line);
            assert_eq!(gi.globs[0].actual(), actual);
            assert!(gi.globs[0].is_only_dir());
        }
    }

    #[test]
    fn malformed_character_class_does_not_match_by_default() {
        let mut builder = GitignoreBuilder::new("");
        assert!(builder.add_line(None, "[abc").is_err());
        assert!(builder.build().unwrap().matched("[abc", false).is_none());
        builder.allow_unclosed_class(true).add_line(None, "[abc").unwrap();
        assert!(builder.build().unwrap().matched("[abc", false).is_ignore());
    }

    #[test]
    fn slash_only_rules_do_not_match_the_synthetic_root() {
        for pattern in ["/", "!/", "//", "!//"] {
            let gi = gi_from_str("", pattern);
            assert!(gi.matched("file", false).is_none());
            assert!(gi.matched("", true).is_none());
            assert!(gi.matched_path_or_any_parents("dir/file", false).is_none());
        }
    }

    #[derive(Debug)]
    struct CancelParsing(std::sync::atomic::AtomicUsize);

    impl super::IgnoreFileReader for CancelParsing {
        fn read(&self, _: &std::path::Path) -> std::io::Result<Vec<u8>> {
            Ok(b"accepted-in-stage\n{\nnever-committed\n".to_vec())
        }

        fn check(&self) -> std::io::Result<()> {
            use std::sync::atomic::Ordering;
            if self.0.fetch_add(1, Ordering::Relaxed) >= 4 {
                Err(std::io::Error::new(ErrorKind::Interrupted, "cancel injected"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn canceled_rule_file_cannot_publish_staged_rules() {
        let mut builder = GitignoreBuilder::new("");
        builder.add_line(None, "earlier").unwrap();
        builder.set_reader(Some(std::sync::Arc::new(CancelParsing(0.into()))));
        let err = builder.add("canceled-rules").unwrap();
        assert!(err.is_partial(), "{err:?}");
        assert!(err.is_ignore_reader_failure());
        assert!(err.clone().is_ignore_reader_failure());
        let gi = builder.build().unwrap();
        assert!(gi.matched("earlier", false).is_ignore());
        assert!(gi.matched("accepted-in-stage", false).is_none());
    }

    #[test]
    fn invalid_utf8_preserves_later_patterns() {
        let td = TempDir::new().unwrap();
        let path = td.path().join(".gitignore");
        std::fs::write(
            &path,
            b"\xef\xbb\xbfbefore\r\n\xff\xfe\r\nafter\r\nspace\\ \r\nlast",
        )
        .unwrap();
        let mut builder = GitignoreBuilder::new(td.path());
        let err = builder.add(&path).unwrap();
        assert!(err.to_string().contains("line 2"));
        assert_eq!(err.io_error().unwrap().kind(), ErrorKind::InvalidData);
        let gi = builder.build().unwrap();
        assert!(gi.matched("before", false).is_ignore());
        assert!(gi.matched("after", false).is_ignore());
        assert!(gi.matched("space ", false).is_ignore());
        assert!(gi.matched("last", false).is_ignore());
    }

    macro_rules! ignored {
        ($name:ident, $root:expr, $gi:expr, $path:expr) => {
            ignored!($name, $root, $gi, $path, false);
        };
        ($name:ident, $root:expr, $gi:expr, $path:expr, $is_dir:expr) => {
            #[test]
            fn $name() {
                let gi = gi_from_str($root, $gi);
                assert!(gi.matched($path, $is_dir).is_ignore());
            }
        };
    }

    macro_rules! not_ignored {
        ($name:ident, $root:expr, $gi:expr, $path:expr) => {
            not_ignored!($name, $root, $gi, $path, false);
        };
        ($name:ident, $root:expr, $gi:expr, $path:expr, $is_dir:expr) => {
            #[test]
            fn $name() {
                let gi = gi_from_str($root, $gi);
                assert!(!gi.matched($path, $is_dir).is_ignore());
            }
        };
    }

    const ROOT: &'static str = "/home/foobar/rust/rg";

    // See: https://github.com/BurntSushi/ripgrep/issues/1764
    #[test]
    fn root_directory() {
        for root in ["/home/andrew/foo", "src/foo", "./src/foo"] {
            let gi = gi_from_str(root, "foo/");
            assert!(gi.matched(root, true).is_ignore());
            assert!(gi.matched(root, false).is_none());
            assert!(gi.matched(format!("{root}/foo"), true).is_ignore());

            // Parent matching only considers paths below the root. The root
            // itself must still strip to an empty path without panicking.
            assert!(gi.matched_path_or_any_parents(root, true).is_none());

            let gi = gi_from_str(root, "/foo/");
            assert!(gi.matched(root, true).is_none());
            assert!(gi.matched(format!("{root}/foo"), true).is_ignore());
        }
    }

    ignored!(ig1, ROOT, "months", "months");
    ignored!(ig2, ROOT, "*.lock", "Cargo.lock");
    ignored!(ig3, ROOT, "*.rs", "src/main.rs");
    ignored!(ig4, ROOT, "src/*.rs", "src/main.rs");
    ignored!(ig5, ROOT, "/*.c", "cat-file.c");
    ignored!(ig6, ROOT, "/src/*.rs", "src/main.rs");
    ignored!(ig7, ROOT, "!src/main.rs\n*.rs", "src/main.rs");
    ignored!(ig8, ROOT, "foo/", "foo", true);
    ignored!(ig9, ROOT, "**/foo", "foo");
    ignored!(ig10, ROOT, "**/foo", "src/foo");
    ignored!(ig11, ROOT, "**/foo/**", "src/foo/bar");
    ignored!(ig12, ROOT, "**/foo/**", "wat/src/foo/bar/baz");
    ignored!(ig13, ROOT, "**/foo/bar", "foo/bar");
    ignored!(ig14, ROOT, "**/foo/bar", "src/foo/bar");
    ignored!(ig15, ROOT, "abc/**", "abc/x");
    ignored!(ig16, ROOT, "abc/**", "abc/x/y");
    ignored!(ig17, ROOT, "abc/**", "abc/x/y/z");
    ignored!(ig18, ROOT, "a/**/b", "a/b");
    ignored!(ig19, ROOT, "a/**/b", "a/x/b");
    ignored!(ig20, ROOT, "a/**/b", "a/x/y/b");
    ignored!(ig21, ROOT, r"\!xy", "!xy");
    ignored!(ig22, ROOT, r"\#foo", "#foo");
    ignored!(ig23, ROOT, "foo", "./foo");
    ignored!(ig24, ROOT, "target", "grep/target");
    ignored!(ig25, ROOT, "Cargo.lock", "./tabwriter-bin/Cargo.lock");
    ignored!(ig26, ROOT, "/foo/bar/baz", "./foo/bar/baz");
    ignored!(ig27, ROOT, "foo/", "xyz/foo", true);
    ignored!(ig28, "./src", "/llvm/", "./src/llvm", true);
    ignored!(ig29, ROOT, "node_modules/ ", "node_modules", true);
    ignored!(ig30, ROOT, "**/", "foo/bar", true);
    ignored!(ig31, ROOT, "path1/*", "path1/foo");
    ignored!(ig32, ROOT, ".a/b", ".a/b");
    ignored!(ig33, "./", ".a/b", ".a/b");
    ignored!(ig34, ".", ".a/b", ".a/b");
    ignored!(ig35, "./.", ".a/b", ".a/b");
    ignored!(ig36, "././", ".a/b", ".a/b");
    ignored!(ig37, "././.", ".a/b", ".a/b");
    ignored!(ig38, ROOT, "\\[", "[");
    ignored!(ig39, ROOT, "\\?", "?");
    ignored!(ig40, ROOT, "\\*", "*");
    ignored!(ig41, ROOT, "\\a", "a");
    ignored!(ig42, ROOT, "s*.rs", "sfoo.rs");
    ignored!(ig43, ROOT, "**", "foo.rs");
    ignored!(ig44, ROOT, "**/**/*", "a/foo.rs");

    not_ignored!(ignot1, ROOT, "amonths", "months");
    not_ignored!(ignot2, ROOT, "monthsa", "months");
    not_ignored!(ignot3, ROOT, "/src/*.rs", "src/grep/src/main.rs");
    not_ignored!(ignot4, ROOT, "/*.c", "mozilla-sha1/sha1.c");
    not_ignored!(ignot5, ROOT, "/src/*.rs", "src/grep/src/main.rs");
    not_ignored!(ignot6, ROOT, "*.rs\n!src/main.rs", "src/main.rs");
    not_ignored!(ignot7, ROOT, "foo/", "foo", false);
    not_ignored!(ignot8, ROOT, "**/foo/**", "wat/src/afoo/bar/baz");
    not_ignored!(ignot9, ROOT, "**/foo/**", "wat/src/fooa/bar/baz");
    not_ignored!(ignot10, ROOT, "**/foo/bar", "foo/src/bar");
    not_ignored!(ignot11, ROOT, "#foo", "#foo");
    not_ignored!(ignot12, ROOT, "\n\n\n", "foo");
    not_ignored!(ignot13, ROOT, "foo/**", "foo", true);
    not_ignored!(
        ignot14,
        "./third_party/protobuf",
        "m4/ltoptions.m4",
        "./third_party/protobuf/csharp/src/packages/repositories.config"
    );
    not_ignored!(ignot15, ROOT, "!/bar", "foo/bar");
    not_ignored!(ignot16, ROOT, "*\n!**/", "foo", true);
    not_ignored!(ignot17, ROOT, "src/*.rs", "src/grep/src/main.rs");
    not_ignored!(ignot18, ROOT, "path1/*", "path2/path1/foo");
    not_ignored!(ignot19, ROOT, "s*.rs", "src/foo.rs");

    // A bare "!" leaves no pattern behind, the way git treats it. Git allows
    // a negation marker with nothing after it, but that means the line is a
    // no-op (gitignore(5)): it neither ignores nor re-includes anything.
    // Previously, ripgrep compiled a bare "!" into a "**/" whitelist that
    // matched everything, re-including the whole subtree.
    ignored!(ig_bare_negation_after_ignore, ROOT, ".venv\n!", "a/.venv");
    ignored!(ig_bare_negation_cancels_ignore, ROOT, "*.tmp\n!", "a/x.tmp");
    ignored!(ig_ignore_after_bare_negation, ROOT, "!\n*.tmp", "a/x.tmp");
    not_ignored!(ig_bare_negation_only, ROOT, "!", "a/x.tmp");

    #[test]
    fn test_issue_2745() {
        let gi = GitignoreBuilder::new(ROOT)
            .add_str(None, r#"*[\<\>\:\"\/\\\|\?\*]*"#)
            .unwrap()
            .build()
            .unwrap();
        assert!(
            !gi.matched("folder/bar.txt", false).is_ignore(),
            "folder/bar.txt should not be ignored"
        );
        assert!(
            !gi.matched("foo.txt", false).is_ignore(),
            "foo.txt should not be ignored"
        );
    }

    fn bytes(s: &str) -> Vec<u8> {
        s.to_string().into_bytes()
    }

    fn path_string<P: AsRef<Path>>(path: P) -> String {
        path.as_ref().to_str().unwrap().to_string()
    }

    #[test]
    fn trailing_spaces_after_escaped_space() {
        let gi = gi_from_str(ROOT, "foo\\   ");
        assert!(gi.matched("foo ", false).is_ignore());
        assert!(!gi.matched("foo", false).is_ignore());
        assert!(!gi.matched("foo  ", false).is_ignore());
    }

    #[test]
    fn trailing_unescaped_spaces() {
        let gi = gi_from_str(ROOT, "foo  ");
        assert!(gi.matched("foo", false).is_ignore());
        assert!(!gi.matched("foo ", false).is_ignore());
    }

    #[test]
    fn trailing_escaped_space() {
        let gi = gi_from_str(ROOT, "foo\\ ");
        assert!(gi.matched("foo ", false).is_ignore());
        assert!(!gi.matched("foo", false).is_ignore());
    }

    #[test]
    fn parse_excludes_file1() {
        let data = bytes("[core]\nexcludesFile = /foo/bar");
        let got = super::parse_excludes_file(&data).unwrap();
        assert_eq!(path_string(got), "/foo/bar");
    }

    #[test]
    fn parse_excludes_file2() {
        let data = bytes("[core]\nexcludesFile = ~/foo/bar");
        let got = super::parse_excludes_file(&data).unwrap();
        assert_eq!(path_string(got), super::expand_tilde("~/foo/bar"));
    }

    #[test]
    fn parse_excludes_file3() {
        let data = bytes("[core]\nexcludeFile = /foo/bar");
        assert!(super::parse_excludes_file(&data).is_none());
    }

    #[test]
    fn parse_excludes_file4() {
        let data = bytes("[core]\nexcludesFile = \"~/foo/bar\"");
        let got = super::parse_excludes_file(&data);
        assert_eq!(
            path_string(got.unwrap()),
            super::expand_tilde("~/foo/bar")
        );
    }

    #[test]
    fn parse_excludes_file5() {
        let data = bytes("[core]\nexcludesFile = \" \"~/foo/bar \" \"");
        let got = super::parse_excludes_file(&data).unwrap();
        assert_eq!(path_string(got), " ~/foo/bar  ");
    }

    #[test]
    fn parse_excludes_file6() {
        let data = bytes("[core]\nexcludesFile = C:/Users/RUNNER~1/foo/bar");
        let got = super::parse_excludes_file(&data).unwrap();
        assert_eq!(path_string(got), "C:/Users/RUNNER~1/foo/bar");
    }

    #[test]
    fn config_honors_sections_last_assignment_quotes_and_comments() {
        let data = br#"[other]
excludesFile = /decoy
[core]
excludesFile = /first
[core "subsection"]
excludesFile = /subsection
[cOrE]
ExcludesFile = "C:\\some folder\\rules#1" ; retained path
"#;
        assert_eq!(super::parse_excludes_file(data).unwrap(), std::path::Path::new(r"C:\some folder\rules#1"));
        let empty = b"[core]\nexcludesFile=\n[other]\nexcludesFile=decoy\n";
        assert_eq!(super::parse_excludes_file(empty).unwrap(), PathBuf::new());
        let continued = b"[core]\r\nexcludesFile = \"space \\\r\npath\"\r\n";
        assert_eq!(super::parse_excludes_file(continued).unwrap(), PathBuf::from("space path"));
        let same_line = b"[core] excludesFile=same-line";
        assert_eq!(super::parse_excludes_file(same_line).unwrap(), PathBuf::from("same-line"));
    }

    #[test]
    fn config_routing_honors_overrides_nosystem_and_relative_includes() {
        use std::{fs, path::Path};
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let xdg = td.path().join("xdg");
        fs::create_dir(&home).unwrap();
        fs::create_dir_all(xdg.join("git")).unwrap();
        fs::write(home.join(".gitconfig"), "[core]\nexcludesFile=home\n").unwrap();
        fs::write(xdg.join("git/config"), "[core]\nexcludesFile=xdg\n").unwrap();
        let system = td.path().join("system");
        fs::write(&system, "[core]\nexcludesFile=system\n").unwrap();
        let override_path = td.path().join("override");
        let config = |override_value, no_system| super::GitConfigPaths::from_values(
            Some(home.clone()), Some(xdg.clone()), override_value, Some(system.clone()), no_system,
        ).excludes_path(None).unwrap().unwrap();
        assert_eq!(config(None, None), Path::new("home"));
        assert_eq!(config(Some(override_path.clone()), None), Path::new("system"));
        fs::write(&override_path, b"").unwrap();
        assert_eq!(config(Some(override_path.clone()), Some("false")), Path::new("system"));
        assert_eq!(config(Some(override_path.clone()), Some("YeS")), xdg.join("git/ignore"));
        assert_eq!(config(Some(PathBuf::new()), Some("1")), xdg.join("git/ignore"));
        for flag in ["0x1", "-1", "01", "1k"] {
            assert_eq!(config(Some(PathBuf::new()), Some(flag)), xdg.join("git/ignore"));
        }
        for flag in ["0", "0x0", "off", "09"] {
            assert_eq!(config(Some(PathBuf::new()), Some(flag)), Path::new("system"));
        }

        fs::write(&override_path, "[other]\nexcludesFile=decoy\n").unwrap();
        assert_eq!(config(Some(override_path.clone()), Some("on")), xdg.join("git/ignore"));
        fs::write(&override_path, "[core]\nexcludesFile=first\n[include]\npath=extra\n").unwrap();
        fs::write(td.path().join("extra"), "[core]\nexcludesFile=\"include rules\"\n").unwrap();
        assert_eq!(config(Some(override_path.clone()), Some("1")), Path::new("include rules"));
        fs::write(&override_path, "[include]\npath=extra\n[core]\nexcludesFile=last\n").unwrap();
        assert_eq!(config(Some(override_path), Some("1")), Path::new("last"));
    }

    #[test]
    fn config_reader_sees_only_enabled_optional_sources_and_preserves_policy_failure() {
        #[derive(Debug, Default)]
        struct Reader(std::sync::Mutex<Vec<PathBuf>>);

        impl super::IgnoreFileReader for Reader {
            fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
                self.0.lock().unwrap().push(path.to_path_buf());
                match path.to_str().unwrap() {
                    "override" => Err(std::io::Error::from(ErrorKind::NotFound)),
                    "system" => Err(std::io::Error::other("policy rejected config")),
                    _ => panic!("unexpected config source {path:?}"),
                }
            }

            fn check(&self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let reader = Reader::default();
        let config = |flag| super::GitConfigPaths::from_values(
            Some(PathBuf::from("home")),
            None,
            Some(PathBuf::from("override")),
            Some(PathBuf::from("system")),
            Some(flag),
        );
        let default = Path::new("home").join(".config/git/ignore");
        assert_eq!(config("true").excludes_path(Some(&reader)).unwrap(), Some(default));
        assert_eq!(*reader.0.lock().unwrap(), [PathBuf::from("override")]);
        let err = config("off").excludes_path(Some(&reader)).unwrap_err();
        assert!(err.is_ignore_reader_failure());
        assert_eq!(err.io_error().unwrap().kind(), ErrorKind::Other);
        assert_eq!(*reader.0.lock().unwrap(), [
            PathBuf::from("override"),
            PathBuf::from("override"),
            PathBuf::from("system"),
        ]);
    }

    #[test]
    fn expand_tilde_leading() {
        let Some(home) = super::home_dir() else { return };
        let home = home.to_str().unwrap();
        assert_eq!(super::expand_tilde("~"), home);
        assert_eq!(
            super::expand_tilde("~/foo/bar"),
            format!("{home}/foo/bar")
        );
        #[cfg(windows)]
        assert_eq!(super::expand_tilde(r"~\foo"), format!(r"{home}\foo"));
        #[cfg(not(windows))]
        assert_eq!(super::expand_tilde(r"~\foo"), r"~\foo");
    }

    #[test]
    fn expand_tilde_not_leading() {
        for path in [
            "/foo/bar",
            "/foo~/bar",
            "/foo/~/bar",
            "C:/PROGRA~1/foo",
            // %TEMP% on GitHub Actions Windows runners, as an 8.3 short name:
            "C:/Users/RUNNER~1/AppData/Local/Temp/foo",
        ] {
            assert_eq!(super::expand_tilde(path), path);
        }
    }

    // See: https://github.com/BurntSushi/ripgrep/issues/106
    #[test]
    fn regression_106() {
        gi_from_str("/", " ");
    }

    #[test]
    fn case_insensitive() {
        let gi = GitignoreBuilder::new(ROOT)
            .case_insensitive(true)
            .unwrap()
            .add_str(None, "*.html")
            .unwrap()
            .build()
            .unwrap();
        assert!(gi.matched("foo.html", false).is_ignore());
        assert!(gi.matched("foo.HTML", false).is_ignore());
        assert!(!gi.matched("foo.htm", false).is_ignore());
        assert!(!gi.matched("foo.HTM", false).is_ignore());
    }

    ignored!(cs1, ROOT, "*.html", "foo.html");
    not_ignored!(cs2, ROOT, "*.html", "foo.HTML");
    not_ignored!(cs3, ROOT, "*.html", "foo.htm");
    not_ignored!(cs4, ROOT, "*.html", "foo.HTM");

    // An empty builder must still retain the root it was created with.
    // Callers that build a matcher per directory use `path()` to walk
    // relative to it, so dropping the root breaks them.
    //
    // See: https://github.com/BurntSushi/ripgrep/issues/3584
    #[test]
    fn empty_builder_preserves_root() {
        let gi = GitignoreBuilder::new(ROOT).build().unwrap();
        assert_eq!(gi.path(), Path::new(ROOT));
        assert!(gi.is_empty());
        assert_eq!(0, gi.len());
        assert_eq!(0, gi.num_ignores());
        assert_eq!(0, gi.num_whitelists());
        assert!(!gi.matched("anything", false).is_ignore());
    }
}

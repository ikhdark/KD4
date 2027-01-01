//! Validation and matching for walk filters.

use std::io;

const INVALID_FILTERS: &str = "walk filters require at most 64 nonempty patterns, each at most 256 UTF-8 bytes and without NUL";

/// Case-sensitive wildcards, independent of platform and gitignore. A pattern
/// without a separator matches basenames, one with a separator the path below
/// the root. `*` matches zero or more Unicode characters of a name, `?` one,
/// `**` any number of directories. Everything else is literal. File patterns never prune directories needed for coverage;
/// with them, directories are traversed but not returned. Directory exclusions
/// prune traversal; the selected root is never excluded.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkFilters {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_directories: Vec<String>,
}

impl WalkFilters {
    pub fn validate(&self) -> io::Result<()> {
        let mut patterns = self.include.iter().chain(&self.exclude_directories);
        if patterns.clone().count() > 64
            || patterns.any(|pattern| {
                pattern.is_empty() || pattern.len() > 256 || pattern.contains('\0')
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                INVALID_FILTERS,
            ));
        }
        Ok(())
    }
}

enum Pattern {
    Name(Vec<char>),
    Path(Vec<Vec<char>>),
}

const ANY_DIRECTORIES: [char; 2] = ['*', '*'];

impl Pattern {
    fn new(pattern: &str) -> Self {
        if !pattern.contains(['/', '\\']) {
            return Self::Name(pattern.chars().collect());
        }
        Self::Path(components(pattern))
    }

    fn matches(&self, name: &[char], path: &[Vec<char>]) -> bool {
        match self {
            Self::Name(pattern) => name_matches(pattern, name),
            Self::Path(pattern) => path_matches(pattern, path),
        }
    }

    /// Whether something below the directory can match.
    fn reaches_below(&self, directory: &[Vec<char>]) -> bool {
        let Self::Path(pattern) = self else { return true };
        for (index, name) in directory.iter().enumerate() {
            match pattern.get(index) {
                Some(part) if *part == ANY_DIRECTORIES => return true,
                Some(part) if name_matches(part, name) => {}
                _ => return false,
            }
        }
        pattern.len() > directory.len()
    }
}

pub(super) fn components(path: &str) -> Vec<Vec<char>> {
    path.split(['/', '\\']).filter(|part| !matches!(*part, "" | ".")).map(|part| part.chars().collect()).collect()
}

fn path_matches(pattern: &[Vec<char>], path: &[Vec<char>]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if *first == ANY_DIRECTORIES => (0..=path.len()).any(|skip| path_matches(rest, &path[skip..])),
        Some((first, rest)) => path.split_first()
            .is_some_and(|(name, below)| name_matches(first, name) && path_matches(rest, below)),
    }
}

pub(crate) struct PreparedWalkFilters {
    include: Vec<Pattern>,
    exclude_directories: Vec<Pattern>,
}

impl PreparedWalkFilters {
    pub(crate) fn new(filters: &WalkFilters) -> Self {
        let prepare = |patterns: &[String]| patterns.iter().map(|pattern| Pattern::new(pattern)).collect::<Vec<_>>();
        Self {
            include: prepare(&filters.include),
            exclude_directories: prepare(&filters.exclude_directories),
        }
    }

    /// Whether a pattern needs the path below the root, and not only the name.
    pub(crate) fn match_paths(&self) -> bool {
        self.include.iter().chain(&self.exclude_directories).any(|pattern| matches!(pattern, Pattern::Path(_)))
    }

    pub(crate) fn includes_file(&self, name: &[char], path: &[Vec<char>]) -> bool {
        self.include.is_empty() || self.include.iter().any(|pattern| pattern.matches(name, path))
    }

    pub(crate) fn excludes_directory(&self, name: &[char], path: &[Vec<char>]) -> bool {
        self.exclude_directories.iter().any(|pattern| pattern.matches(name, path))
            || (!self.include.is_empty() && !self.include.iter().any(|pattern| pattern.reaches_below(path)))
    }
}

fn name_matches(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    let mut retry = 0;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = n;
        } else if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if let Some(index) = star {
            retry += 1;
            n = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

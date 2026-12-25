//! Validation and matching for basename and root-relative walk filters.

use std::io;

const INVALID_FILTERS: &str = "walk filters require at most 64 nonempty patterns, each at most 256 UTF-8 bytes; basename patterns forbid separators and NUL; path patterns must be root-relative with / or \\ separators, no empty/dot/parent segments, colon or NUL, and ** only as a whole segment";

/// Case-sensitive basename wildcards, independent of platform and gitignore.
/// `*` matches zero or more Unicode characters; `?` matches one. Everything
/// else is literal. File filters never prune directories needed for coverage;
/// with include patterns, directories are traversed but not returned. Explicit
/// path patterns are anchored to the selected root, accept `/` or `\` separators,
/// and match case-sensitively. `*` and `?` stay within a segment; a whole-segment
/// `**` matches zero or more segments. Other characters are literal. Include
/// groups are unioned; either exclusion group wins. Only directory exclusions
/// prune traversal; the selected root is never excluded.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WalkFilters {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_directory_paths: Vec<String>,
}

impl WalkFilters {
    pub fn is_empty(&self) -> bool {
        !self.has_file_includes()
            && self.exclude.is_empty()
            && self.exclude_directories.is_empty()
            && self.exclude_paths.is_empty()
            && self.exclude_directory_paths.is_empty()
    }

    pub fn has_file_includes(&self) -> bool {
        !self.include.is_empty() || !self.include_paths.is_empty()
    }

    pub(crate) fn has_path_patterns(&self) -> bool {
        !self.include_paths.is_empty()
            || !self.exclude_paths.is_empty()
            || !self.exclude_directory_paths.is_empty()
    }

    pub fn validate(&self) -> io::Result<()> {
        let basename_patterns = self
            .include
            .iter()
            .chain(&self.exclude)
            .chain(&self.exclude_directories);
        let path_patterns = self
            .include_paths
            .iter()
            .chain(&self.exclude_paths)
            .chain(&self.exclude_directory_paths);
        if basename_patterns.clone().count() + path_patterns.clone().count() > 64
            || basename_patterns.into_iter().any(|pattern| {
                pattern.is_empty() || pattern.len() > 256 || pattern.contains(['/', '\\', '\0'])
            })
            || path_patterns.into_iter().any(|pattern| {
                pattern.is_empty()
                    || pattern.len() > 256
                    || pattern.contains(['\0', ':'])
                    || pattern.split(['/', '\\']).any(|segment| {
                        segment.is_empty()
                            || segment == "."
                            || segment == ".."
                            || (segment.contains("**") && segment != "**")
                    })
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

pub(crate) struct PreparedWalkFilters {
    include: Vec<Vec<char>>,
    exclude: Vec<Vec<char>>,
    exclude_directories: Vec<Vec<char>>,
    include_paths: Vec<Vec<Vec<char>>>,
    exclude_paths: Vec<Vec<Vec<char>>>,
    exclude_directory_paths: Vec<Vec<Vec<char>>>,
}

impl PreparedWalkFilters {
    pub(crate) fn new(filters: &WalkFilters) -> Self {
        let prepare = |patterns: &[String]| -> Vec<Vec<char>> {
            patterns
                .iter()
                .map(|pattern| pattern.chars().collect())
                .collect()
        };
        let prepare_paths = |patterns: &[String]| -> Vec<Vec<Vec<char>>> {
            patterns
                .iter()
                .map(|pattern| {
                    pattern
                        .split(['/', '\\'])
                        .map(|segment| segment.chars().collect())
                        .collect()
                })
                .collect()
        };
        Self {
            include: prepare(&filters.include),
            exclude: prepare(&filters.exclude),
            exclude_directories: prepare(&filters.exclude_directories),
            include_paths: prepare_paths(&filters.include_paths),
            exclude_paths: prepare_paths(&filters.exclude_paths),
            exclude_directory_paths: prepare_paths(&filters.exclude_directory_paths),
        }
    }

    pub(crate) fn includes_file(&self, name: &[char], path: &[&[char]]) -> bool {
        ((self.include.is_empty() && self.include_paths.is_empty())
            || self
                .include
                .iter()
                .any(|pattern| basename_matches(pattern, name))
            || self
                .include_paths
                .iter()
                .any(|pattern| relative_path_matches(pattern, path)))
            && !self
                .exclude
                .iter()
                .any(|pattern| basename_matches(pattern, name))
            && !self
                .exclude_paths
                .iter()
                .any(|pattern| relative_path_matches(pattern, path))
    }

    pub(crate) fn excludes_directory(&self, name: &[char], path: &[&[char]]) -> bool {
        self.exclude_directories
            .iter()
            .any(|pattern| basename_matches(pattern, name))
            || self
                .exclude_directory_paths
                .iter()
                .any(|pattern| relative_path_matches(pattern, path))
    }
}

fn relative_path_matches(pattern: &[Vec<char>], path: &[&[char]]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut globstar = None;
    let mut retry = 0;
    while n < path.len() {
        if p < pattern.len() && pattern[p].as_slice() == ['*', '*'] {
            globstar = Some(p);
            p += 1;
            retry = n;
        } else if p < pattern.len() && basename_matches(&pattern[p], path[n]) {
            p += 1;
            n += 1;
        } else if let Some(index) = globstar {
            retry += 1;
            n = retry;
            p = index + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p].as_slice() == ['*', '*'] {
        p += 1;
    }
    p == pattern.len()
}

fn basename_matches(pattern: &[char], name: &[char]) -> bool {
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

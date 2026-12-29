//! Validation and matching for basename walk filters.

use std::io;

const INVALID_FILTERS: &str = "walk filters require at most 64 nonempty basename patterns, each at most 256 UTF-8 bytes and without separators or NUL";

/// Case-sensitive basename wildcards, independent of platform and gitignore.
/// `*` matches zero or more Unicode characters; `?` matches one. Everything
/// else is literal. File patterns never prune directories needed for coverage;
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
                pattern.is_empty() || pattern.len() > 256 || pattern.contains(['/', '\\', '\0'])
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
    exclude_directories: Vec<Vec<char>>,
}

impl PreparedWalkFilters {
    pub(crate) fn new(filters: &WalkFilters) -> Self {
        let prepare = |patterns: &[String]| -> Vec<Vec<char>> {
            patterns
                .iter()
                .map(|pattern| pattern.chars().collect())
                .collect()
        };
        Self {
            include: prepare(&filters.include),
            exclude_directories: prepare(&filters.exclude_directories),
        }
    }

    pub(crate) fn includes_file(&self, name: &[char]) -> bool {
        self.include.is_empty()
            || self
                .include
                .iter()
                .any(|pattern| basename_matches(pattern, name))
    }

    pub(crate) fn excludes_directory(&self, name: &[char]) -> bool {
        self.exclude_directories
            .iter()
            .any(|pattern| basename_matches(pattern, name))
    }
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

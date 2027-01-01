//! Owns what a package and its declared dependencies are, whichever tool manages them.

use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ecosystem {
    Cargo,
    Npm,
    Python,
}

impl Ecosystem {
    /// The form of a name under which all its spellings are equal.
    pub(crate) fn key(self, name: &str) -> String {
        match self {
            Self::Cargo => name.replace('_', "-"),
            Self::Npm => name.to_owned(),
            Self::Python => {
                let parts = name.split(['-', '_', '.']).filter(|part| !part.is_empty());
                parts.map(str::to_lowercase).collect::<Vec<_>>().join("-")
            }
        }
    }

    /// How sources name a package that has no other library name.
    pub(crate) fn code_name(self, name: &str) -> String {
        match self {
            Self::Cargo => name.replace('-', "_"),
            Self::Npm => name.to_owned(),
            Self::Python => self.key(name).replace('-', "_"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    Normal,
    Build,
    Development,
    Peer,
}

#[derive(Clone, Debug)]
pub struct Dependency {
    /// The name of the package, not the one that a manifest gives it locally.
    pub name: String,
    /// The name that sources use.
    pub code_name: String,
    pub kind: DependencyKind,
    pub requirement: Option<String>,
    /// Whether the workspace declares it and this package only refers to that.
    pub is_inherited: bool,
    pub is_optional: bool,
    pub features: Vec<String>,
    /// The directory of the package in this repository that it names by path.
    pub directory: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Package {
    pub name: String,
    /// Relative to the repository, with `/`; empty for its root.
    pub directory: String,
    pub manifest: String,
    pub ecosystem: Ecosystem,
    pub version: Option<String>,
    /// How code names its library; None if it has none.
    pub library: Option<String>,
    pub programs: Vec<String>,
    pub dependencies: Vec<Dependency>,
    /// The directory of the manifest that shares dependencies with this one.
    pub workspace: Option<String>,
}

/// A copy in this repository that stands in for a published package.
#[derive(Clone, Debug, Serialize)]
pub struct Patch {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
}

pub(crate) fn join(directory: &str, path: &str) -> String {
    let mut parts = directory.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                // A path above the repository has no name relative to it.
                if parts.last().is_none_or(|part| *part == "..") { parts.push("..") } else { parts.pop(); }
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// The directory of a path, and its file name.
pub(crate) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Whether the directory is `outer` or lies in it.
pub(crate) fn is_within(path: &str, outer: &str) -> bool {
    outer.is_empty() || path.strip_prefix(outer).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

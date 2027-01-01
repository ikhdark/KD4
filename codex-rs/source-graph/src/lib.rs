//! Owns the dependency graph of the Rust sources in a Cargo workspace, without compiling them.
//!
//! It follows `use` declarations, paths, struct fields and enum variants to their declarations across
//! files, modules and packages. It does not know types beyond those that the text writes down: method
//! calls, trait bounds, macro output and borrows are left to the compiler. An answer that something is
//! missing is only given where everything that could declare it was read.

mod alike;
mod attributes;
mod cache;
mod causes;
mod facts;
mod macros;
mod manifest;
mod modules;
mod resolve;
mod syntax;
mod types;
mod unresolved;

use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use serde::Serialize;

pub use alike::names_alike;
pub use cache::has_read;
pub use causes::Cause;
pub use causes::causes;
pub use unresolved::Kind;
pub use unresolved::Unresolved;

use manifest::Workspace;
use modules::Modules;
use resolve::Resolver;
use unresolved::Finder;

/// How much of the workspace the graph holds.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Coverage {
    pub packages: usize,
    pub files: usize,
    pub modules: usize,
}

/// Why there is no graph. One with holes would call declared names missing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unavailable {
    NoWorkspace,
    /// The workspace was not read completely in the time given. What was read is kept for the next try.
    OutOfTime,
}

pub struct SourceGraph {
    workspace: Workspace,
    modules: Modules,
}

impl SourceGraph {
    /// Read the workspace around a directory.
    pub fn read(directory: &Path, budget: Duration) -> Result<Self, Unavailable> {
        let deadline = Instant::now() + budget;
        let workspace = Workspace::around(&manifest::lexical(directory)).ok_or(Unavailable::NoWorkspace)?;
        let modules = Modules::read(&workspace, deadline);
        if modules.is_complete { Ok(Self { workspace, modules }) } else { Err(Unavailable::OutOfTime) }
    }

    pub fn root(&self) -> &Path {
        &self.workspace.root
    }

    pub fn coverage(&self) -> Coverage {
        Coverage { packages: self.workspace.packages.len(), files: self.modules.files.len(), modules: self.modules.modules.len() }
    }

    /// Everything that the sources name although nothing declares it. None if the time is not enough.
    pub fn unresolved(&self, budget: Duration) -> Option<Vec<Unresolved>> {
        Finder::all(&Resolver::new(&self.workspace, &self.modules), Instant::now() + budget)
    }
}

/// A path as results show it: relative to the workspace, with forward slashes.
fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

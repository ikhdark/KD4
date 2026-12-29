//! What a repository declares about its own commands, as the launch analysis asks for it.

use super::RepositoryRunner;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

/// The scripts of a `package.json`.
#[derive(Clone, Debug, Default)]
pub struct Package {
    pub folder: PathBuf,
    pub scripts: BTreeMap<String, String>,
}

/// One command of a recipe, as the runner starts it, with the shell around its text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecipeCommand {
    pub folder: PathBuf,
    pub argv: Vec<String>,
}

#[derive(Clone)]
pub struct Declarations {
    /// The folder of the launch.
    pub folder: PathBuf,
    /// These hold only for that folder.
    pub runners: Vec<RepositoryRunner>,
    /// The nearest `package.json` at or above a folder.
    pub package: fn(&Path) -> Option<Package>,
    /// What `just` or `make` runs in a folder for the recipes and arguments that follow its options.
    pub recipe: fn(&Path, &str, &[String]) -> Option<Vec<RecipeCommand>>,
    /// What a Cargo alias stands for in a folder.
    pub cargo_alias: fn(&Path, &str) -> Option<Vec<String>>,
}

/// Nothing is declared, or nobody looked.
impl Default for Declarations {
    fn default() -> Self {
        Self { folder: PathBuf::new(), runners: Vec::new(), package: |_| None, recipe: |_, _, _| None, cargo_alias: |_, _| None }
    }
}

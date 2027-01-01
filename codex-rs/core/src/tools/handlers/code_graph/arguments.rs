//! The accepted arguments of each inspect_code operation.

use codex_code_graph::flow::Direction as FlowDirection;
use codex_code_graph::queries::dependencies::Direction as DependencyDirection;
use codex_code_graph::queries::usages::Role;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Usages {
    pub(super) symbols: Vec<String>,
    pub(super) declared_in: Option<String>,
    pub(super) used_in: Option<String>,
    #[serde(default)]
    pub(super) roles: Vec<Role>,
    #[serde(default = "yes")]
    pub(super) tests: bool,
    pub(super) callers_depth: Option<u32>,
    pub(super) max_sites: Option<usize>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outline {
    #[serde(default)]
    pub(super) paths: Vec<String>,
    pub(super) query: Option<String>,
    #[serde(default)]
    pub(super) exported_only: bool,
    #[serde(default)]
    pub(super) tests: bool,
    pub(super) limit: Option<usize>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Paths {
    pub(super) to: String,
    pub(super) from: Option<String>,
    #[serde(default)]
    pub(super) tests: bool,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Impact {
    #[serde(default)]
    pub(super) symbols: Vec<String>,
    pub(super) base: Option<String>,
    #[serde(default)]
    pub(super) paths: Vec<String>,
    pub(super) depth: Option<u32>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Flow {
    pub(super) path: String,
    pub(super) line: u32,
    pub(super) variable: Option<String>,
    pub(super) direction: FlowDirection,
    pub(super) levels: Option<u32>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Dependencies {
    pub(super) of: String,
    pub(super) direction: DependencyDirection,
    pub(super) depth: Option<u32>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Unused {
    #[serde(default)]
    pub(super) paths: Vec<String>,
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Runs {
    #[serde(default)]
    pub(super) coverage: Vec<String>,
    #[serde(default)]
    pub(super) changed_only: bool,
    pub(super) base: Option<String>,
    #[serde(default)]
    pub(super) paths: Vec<String>,
    pub(super) output: Option<String>,
    pub(super) output_path: Option<String>,
    pub(super) root: Option<String>,
}

fn yes() -> bool {
    true
}

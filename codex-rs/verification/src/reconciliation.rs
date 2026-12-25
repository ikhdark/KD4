//! Reconcile current source and registered layout observations. The native
//! owner authenticates the mutation, reads files and observes the actual
//! process. Neither command classification nor a successful build is an input.

use serde::Deserialize;
use serde::Serialize;

pub type Revision = [u8; 32];

/// Serialized in version-1 mutation custody. Field order and defaults matter.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub from: String,
    pub to: String,
    pub default: Vec<String>,
    pub explicit: Vec<String>,
    pub override_path: String,
    #[serde(default)]
    pub preserve: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Branch {
    Default,
    ExplicitOverride,
}

impl Contract {
    pub fn branches(&self) -> [(Branch, &[String], &str); 2] {
        [
            (Branch::Default, &self.default, &self.to),
            (
                Branch::ExplicitOverride,
                &self.explicit,
                &self.override_path,
            ),
        ]
    }
}

/// Called only for the exact, closed pipes of a successful direct launch.
pub fn matches_resolution(expected: &str, stdout: &[u8], stderr: &[u8]) -> bool {
    let line = stdout
        .strip_suffix(b"\r\n")
        .or_else(|| stdout.strip_suffix(b"\n"))
        .unwrap_or(stdout);
    !expected.is_empty() && stderr.is_empty() && line == expected.as_bytes()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Complete,
    Limited,
}

pub enum Settlement {
    Current,
    WithGaps,
    Pending,
}

/// A source revision is available only after current endpoint, reference,
/// contract and preservation readback. A historical gap cannot be repaired by
/// a later successful command. Both branches must attest the same revision.
pub fn reconcile(
    revision: Option<Revision>,
    coverage: Coverage,
    contracts: &[Contract],
    observed: impl Fn(usize, Branch) -> Option<Revision>,
    mut missing: impl FnMut(Branch, &[String], &str),
) -> Settlement {
    let mut pending = revision.is_none();
    for (index, contract) in contracts.iter().enumerate() {
        for (branch, argv, expected) in contract.branches() {
            if revision.is_none() || observed(index, branch) != revision {
                pending = true;
                missing(branch, argv, expected);
            }
        }
    }
    if pending {
        return Settlement::Pending;
    }
    match coverage {
        Coverage::Complete => Settlement::Current,
        Coverage::Limited => Settlement::WithGaps,
    }
}

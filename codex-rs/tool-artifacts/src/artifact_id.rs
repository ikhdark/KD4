//! Owns the identity of a retained artifact.

use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolOutputArtifactId(uuid::Uuid);

impl Default for ToolOutputArtifactId {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolOutputArtifactId {
    pub fn new() -> Self {
        Self(uuid::Uuid::now_v7())
    }

    // FromStr also accepts alternate UUID spellings. Public handles used as
    // storage keys must match the exact spelling issued by the owner.
    pub(super) fn parse_canonical(value: &str) -> Option<Self> {
        value.parse::<Self>().ok().filter(|id| id.to_string() == value)
    }
}

impl fmt::Display for ToolOutputArtifactId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for ToolOutputArtifactId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        uuid::Uuid::parse_str(value).map(Self)
    }
}

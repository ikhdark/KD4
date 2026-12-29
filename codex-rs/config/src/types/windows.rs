//! Owns the Windows settings table.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// The `[windows]` table. The desktop app writes it with `config/batchWrite`;
/// `ConfigToml` rejects undeclared tables, and KD4 reads nothing from this one.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct WindowsToml {}

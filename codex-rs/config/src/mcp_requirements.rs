use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;

use crate::mcp_types::McpServerConfig;
use regex_lite::Regex;
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerIdentity {
    Command { command: String },
}

impl<'de> Deserialize<'de> for McpServerIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Keep legacy extra-field tolerance, but never reinterpret a retired
        // URL identity as a command requirement.
        #[derive(Deserialize)]
        struct RawIdentity {
            command: String,
            #[serde(flatten)]
            extra: BTreeMap<String, serde::de::IgnoredAny>,
        }
        let raw = RawIdentity::deserialize(deserializer)?;
        if raw.extra.contains_key("url") {
            return Err(serde::de::Error::custom(
                "MCP identity must specify only a command",
            ));
        }
        Ok(Self::Command {
            command: raw.command,
        })
    }
}

/// String matching operations available to managed MCP server matchers.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "match", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpServerValueMatcher {
    Exact { value: String },
    Prefix { value: String },
    Regex { expression: McpServerRegex },
}

/// An MCP regex expression, with a compilation result shared by its clones.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct McpServerRegex {
    expression: String,
    #[serde(skip)]
    compiled: Arc<OnceLock<Result<Regex, String>>>,
}

impl McpServerRegex {
    pub fn new(expression: impl Into<String>) -> Self {
        Self {
            expression: expression.into(),
            compiled: Arc::default(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.expression
    }

    fn compiled(&self) -> Result<&Regex, &String> {
        self.compiled
            .get_or_init(|| {
                let expression = self.as_str();
                // Validate standalone syntax before placing it in the wrapper:
                // an unbalanced expression must not escape the anchored group.
                Regex::new(expression)
                    .map_err(|err| format!("invalid regex `{expression}`: {err}"))?;
                match Regex::new(&format!(r"\A(?:{expression})\z")) {
                    Ok(regex) => Ok(regex),
                    Err(err) => {
                        // A trailing comment in verbose mode can swallow the
                        // wrapper. A newline terminates that comment. Only try
                        // it after the unchanged wrapper fails, so it cannot
                        // introduce a newline into an ordinary expression.
                        Regex::new(&format!("\\A(?:{expression}\n)\\z")).map_err(|_| {
                            format!(
                                "regex `{expression}` cannot be used for full-value matching: {err}"
                            )
                        })
                    }
                }
            })
            .as_ref()
    }
}

impl fmt::Debug for McpServerRegex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.expression, f)
    }
}

impl PartialEq for McpServerRegex {
    fn eq(&self, other: &Self) -> bool {
        self.expression == other.expression
    }
}

impl Eq for McpServerRegex {}

impl McpServerValueMatcher {
    fn validate(&self) -> Result<(), String> {
        let Self::Regex { expression } = self else {
            return Ok(());
        };

        expression.compiled().map(|_| ()).map_err(Clone::clone)
    }

    fn matches(&self, candidate: &str) -> bool {
        match self {
            Self::Exact { value } => candidate == value,
            Self::Prefix { value } => candidate.starts_with(value),
            Self::Regex { expression } => expression
                .compiled()
                .is_ok_and(|regex| regex.is_match(candidate)),
        }
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct McpServerCommandMatcher {
    pub executable: String,
    pub args: Vec<McpServerValueMatcher>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RawMcpServerCommandIdentity {
    command: McpServerCommandMatcher,
}

/// A requirement for one named MCP server.
///
/// The `Identity` variant preserves the released exact-match contract. The
/// `Command` variant is the matcher-based form accepted under the `identity` key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpServerRequirement {
    Identity { identity: McpServerIdentity },
    Command(McpServerCommandMatcher),
}

#[derive(Deserialize)]
struct RawMcpServerRequirement {
    identity: RawMcpServerIdentity,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawMcpServerIdentity {
    Exact(McpServerIdentity),
    Command(RawMcpServerCommandIdentity),
}

impl<'de> Deserialize<'de> for McpServerRequirement {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let RawMcpServerRequirement { identity } =
            RawMcpServerRequirement::deserialize(deserializer)?;
        match identity {
            RawMcpServerIdentity::Exact(identity) => Ok(Self::Identity { identity }),
            RawMcpServerIdentity::Command(matcher) => Ok(Self::Command(matcher.command)),
        }
    }
}

impl McpServerRequirement {
    pub(crate) fn validate(&self) -> Result<(), String> {
        match self {
            Self::Identity { .. } => Ok(()),
            Self::Command(matcher) => {
                for (index, arg) in matcher.args.iter().enumerate() {
                    arg.validate().map_err(|err| {
                        format!("invalid argument matcher at index {index}: {err}")
                    })?;
                }
                Ok(())
            }
        }
    }

    pub fn matches(&self, server: &McpServerConfig) -> bool {
        match self {
            Self::Identity {
                identity: McpServerIdentity::Command { command },
            } => server.command == *command,
            Self::Command(matcher) => {
                matcher.executable == server.command
                    && matcher.args.len() == server.args.len()
                    && matcher
                        .args
                        .iter()
                        .zip(&server.args)
                        .all(|(matcher, arg)| matcher.matches(arg))
            }
        }
    }
}

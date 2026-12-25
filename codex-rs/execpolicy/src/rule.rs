//! Command prefix rules.

use crate::decision::Decision;
use crate::error::Error;
use crate::error::Result;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::sync::Arc;
pub use crate::network_rule::NetworkRule;
pub use crate::network_rule::NetworkRuleProtocol;
pub(crate) use crate::network_rule::normalize_network_rule_host;

/// Matches a single command token, either a fixed string or one of several allowed alternatives.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PatternToken {
    Single(String),
    Alts(Vec<String>),
}

impl PatternToken {
    pub fn single(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        Ok(Self::Single(value))
    }

    pub fn from_alternatives(alternatives: Vec<String>) -> Result<Self> {
        match alternatives.as_slice() {
            [] => Err(Error::InvalidPattern(
                "pattern alternatives cannot be empty".to_string(),
            )),
            [single] => Self::single(single.clone()),
            _ => Ok(Self::Alts(alternatives)),
        }
    }

    /// Validate a token used in executable position; blank argument tokens are valid.
    pub fn validate_program(&self) -> Result<()> {
        self.alternatives()
            .iter()
            .try_for_each(|name| validate_program_name(name))
    }

    fn matches(&self, token: &str) -> bool {
        match self {
            Self::Single(expected) => expected == token,
            Self::Alts(alternatives) => alternatives.iter().any(|alt| alt == token),
        }
    }

    pub fn alternatives(&self) -> &[String] {
        match self {
            Self::Single(expected) => std::slice::from_ref(expected),
            Self::Alts(alternatives) => alternatives,
        }
    }
}

pub(crate) fn validate_program_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(Error::InvalidPattern("token cannot be empty".to_string()));
    }
    Ok(())
}

/// Prefix matcher for commands with support for alternative match tokens.
/// First token is fixed since we key by the first token in policy.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PrefixPattern {
    pub first: Arc<str>,
    pub rest: Arc<[PatternToken]>,
}

impl PrefixPattern {
    pub(crate) fn matches_args(&self, args: &[String]) -> bool {
        args.len() >= self.rest.len()
            && self
                .rest
                .iter()
                .zip(args)
                .all(|(pattern, arg)| pattern.matches(arg))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleMatch {
    PrefixRuleMatch {
        #[serde(rename = "matchedPrefix")]
        matched_prefix: Vec<String>,
        decision: Decision,
        #[serde(rename = "resolvedProgram", skip_serializing_if = "Option::is_none")]
        resolved_program: Option<AbsolutePathBuf>,
        /// Optional rationale for why this rule exists.
        ///
        /// This can be supplied for any decision and may be surfaced in different contexts
        /// (e.g., prompt reasons or rejection messages).
        #[serde(skip_serializing_if = "Option::is_none")]
        justification: Option<String>,
    },
    HeuristicsRuleMatch {
        command: Vec<String>,
        decision: Decision,
    },
}

impl RuleMatch {
    pub fn decision(&self) -> Decision {
        match self {
            Self::PrefixRuleMatch { decision, .. } => *decision,
            Self::HeuristicsRuleMatch { decision, .. } => *decision,
        }
    }

    pub(crate) fn most_restrictive_decision(matches: &[Self]) -> Option<Decision> {
        matches.iter().map(Self::decision).max()
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PrefixRule {
    pub pattern: PrefixPattern,
    pub decision: Decision,
    pub justification: Option<Arc<str>>,
}

impl PrefixRule {
    pub fn program(&self) -> &str {
        self.pattern.first.as_ref()
    }

    pub(crate) fn materialize_match(
        &self,
        cmd: &[String],
        resolved: Option<&AbsolutePathBuf>,
    ) -> RuleMatch {
        let mut matched_prefix = Vec::with_capacity(self.pattern.rest.len() + 1);
        matched_prefix.push(self.program().to_string());
        matched_prefix.extend_from_slice(&cmd[1..=self.pattern.rest.len()]);
        RuleMatch::PrefixRuleMatch {
            matched_prefix,
            decision: self.decision,
            resolved_program: resolved.cloned(),
            justification: self.justification.as_deref().map(str::to_owned),
        }
    }
}

pub type RuleRef = Arc<PrefixRule>;

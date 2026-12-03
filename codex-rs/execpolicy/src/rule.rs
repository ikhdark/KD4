use crate::decision::Decision;
use crate::error::Error;
use crate::error::Result;
use crate::policy::MatchOptions;
use crate::policy::Policy;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::net::IpAddr;
use std::net::Ipv6Addr;
use std::sync::Arc;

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
        if self
            .alternatives()
            .iter()
            .any(|value| value.trim().is_empty())
        {
            return Err(Error::InvalidPattern("token cannot be empty".to_string()));
        }
        Ok(())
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

    pub fn matches_prefix(&self, cmd: &[String]) -> Option<Vec<String>> {
        let pattern_length = self.rest.len() + 1;
        if cmd.len() < pattern_length || cmd[0] != self.first.as_ref() {
            return None;
        }

        for (pattern_token, cmd_token) in self.rest.iter().zip(&cmd[1..pattern_length]) {
            if !pattern_token.matches(cmd_token) {
                return None;
            }
        }

        Some(cmd[..pattern_length].to_vec())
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

    pub fn with_resolved_program(self, resolved_program: &AbsolutePathBuf) -> Self {
        match self {
            Self::PrefixRuleMatch {
                matched_prefix,
                decision,
                justification,
                ..
            } => Self::PrefixRuleMatch {
                matched_prefix,
                decision,
                resolved_program: Some(resolved_program.clone()),
                justification,
            },
            other => other,
        }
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

    pub fn matches(&self, cmd: &[String]) -> Option<RuleMatch> {
        self.pattern
            .matches_prefix(cmd)
            .map(|matched_prefix| RuleMatch::PrefixRuleMatch {
                matched_prefix,
                decision: self.decision,
                resolved_program: None,
                justification: self.justification.as_deref().map(str::to_owned),
            })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NetworkRuleProtocol {
    Http,
    Https,
    Socks5Tcp,
    Socks5Udp,
}

impl NetworkRuleProtocol {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "http" => Ok(Self::Http),
            "https" | "https_connect" | "http-connect" => Ok(Self::Https),
            "socks5_tcp" => Ok(Self::Socks5Tcp),
            "socks5_udp" => Ok(Self::Socks5Udp),
            other => Err(Error::InvalidRule(format!(
                "network_rule protocol must be one of http, https, socks5_tcp, socks5_udp (got {other})"
            ))),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkRule {
    pub host: String,
    pub protocol: NetworkRuleProtocol,
    pub decision: Decision,
    pub justification: Option<String>,
}

pub(crate) fn normalize_network_rule_host(raw: &str) -> Result<String> {
    let mut host = raw.trim();
    if host.is_empty() {
        return Err(Error::InvalidRule(
            "network_rule host cannot be empty".to_string(),
        ));
    }
    if host.contains("://") || host.contains('/') || host.contains('?') || host.contains('#') {
        return Err(Error::InvalidRule(
            "network_rule host must be a hostname or IP literal (without scheme or path)"
                .to_string(),
        ));
    }

    let bracketed = host.starts_with('[');
    if let Some(stripped) = host.strip_prefix('[') {
        let Some((inside, rest)) = stripped.split_once(']') else {
            return Err(Error::InvalidRule(
                "network_rule host has an invalid bracketed IPv6 literal".to_string(),
            ));
        };
        let port_ok = rest.strip_prefix(':').is_some_and(|port| {
            port.parse::<u16>().is_ok() && port.bytes().all(|c| c.is_ascii_digit())
        });
        if !rest.is_empty() && !port_ok {
            return Err(Error::InvalidRule(format!(
                "network_rule host contains an unsupported suffix: {raw}"
            )));
        }
        host = inside;
    } else if let Some((candidate, port)) = host.rsplit_once(':')
        && !candidate.contains(':')
    {
        if candidate.is_empty()
            || port.parse::<u16>().is_err()
            || !port.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(Error::InvalidRule(
                "network_rule host has an invalid port".to_string(),
            ));
        }
        host = candidate;
    }

    let normalized = if bracketed || host.contains(':') {
        host
    } else {
        host.trim_end_matches('.')
    };
    if normalized.is_empty() {
        return Err(Error::InvalidRule(
            "network_rule host cannot be empty".to_string(),
        ));
    }
    if normalized.contains('*') {
        return Err(Error::InvalidRule(
            "network_rule host must be a specific host; wildcards are not allowed".to_string(),
        ));
    }
    if normalized.chars().any(char::is_whitespace) {
        return Err(Error::InvalidRule(
            "network_rule host cannot contain whitespace".to_string(),
        ));
    }
    if normalized.contains(['[', ']', '@', '\\']) {
        return Err(Error::InvalidRule(
            "network_rule host contains invalid syntax".to_string(),
        ));
    }
    if bracketed || normalized.contains(':') {
        // Bracketed URI input may escape the delimiter. Canonical policy hosts
        // are unbracketed and use a raw delimiter, including numeric 25 scopes.
        let scoped = if bracketed {
            normalized
                .split_once("%25")
                .or_else(|| normalized.split_once('%'))
        } else {
            normalized.split_once('%')
        };
        let (literal, scope) = match scoped {
            Some((literal, scope)) if !scope.is_empty() && !scope.contains('%') => {
                (literal, Some(scope))
            }
            Some(_) => {
                return Err(Error::InvalidRule(
                    "network_rule host has an invalid IPv6 scope".to_string(),
                ));
            }
            None => (normalized, None),
        };
        let ip = literal.parse::<Ipv6Addr>().map_err(|_| {
            Error::InvalidRule("network_rule host has an invalid IPv6 literal".to_string())
        })?;
        return Ok(match scope {
            Some(scope) => format!("{ip}%{scope}"),
            None => ip.to_string(),
        });
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return Ok(ip.to_string());
    }

    Ok(normalized.to_ascii_lowercase())
}

pub type RuleRef = Arc<PrefixRule>;

/// Ensure that every positive example matches at least one rule in this declaration.
pub(crate) fn validate_match_examples(
    policy: &Policy,
    rules: &[RuleRef],
    matches: &[Vec<String>],
) -> Result<()> {
    let options = MatchOptions {
        resolve_host_executables: true,
    };
    for example in matches {
        if !policy.visit_matches(example, &options, |_, _| true) {
            return Err(Error::ExampleDidNotMatch {
                rules: vec![describe_pattern(rules)],
                examples: vec![describe_list(example, |token| describe_text(token))],
                location: None,
            });
        }
    }
    Ok(())
}

/// Ensure that no rule matches any provided negative example.
pub(crate) fn validate_not_match_examples(policy: &Policy, not_matches: &[Vec<String>]) -> Result<()> {
    let options = MatchOptions {
        resolve_host_executables: true,
    };

    for example in not_matches {
        let mut first_pattern = None;
        policy.visit_matches(example, &options, |rule, _| {
            first_pattern = Some(describe_rule_pattern(rule));
            true
        });
        if let Some(rule) = first_pattern {
            return Err(Error::ExampleDidMatch {
                rule,
                example: describe_list(example, |token| describe_text(token)),
                location: None,
            });
        }
    }

    Ok(())
}

// Bound both per-token render work and the number of program/argument alternatives shown.
const MAX_DIAGNOSTIC_ITEMS: usize = 4;
const MAX_DIAGNOSTIC_TOKEN_CHARS: usize = 40;

fn describe_text(text: &str) -> String {
    match text.char_indices().nth(MAX_DIAGNOSTIC_TOKEN_CHARS) {
        Some((end, _)) => format!("{:?}…", &text[..end]),
        None => format!("{text:?}"),
    }
}

fn describe_list<T>(items: &[T], describe: impl FnMut(&T) -> String) -> String {
    let mut output = items
        .iter()
        .take(MAX_DIAGNOSTIC_ITEMS)
        .map(describe)
        .collect::<Vec<_>>();
    if items.len() > MAX_DIAGNOSTIC_ITEMS {
        let omitted = items.len() - MAX_DIAGNOSTIC_ITEMS;
        output.push(format!("… (+{omitted} more)"));
    }
    format!("[{}]", output.join(", "))
}

fn describe_args(args: &[PatternToken]) -> String {
    describe_list(args, |token| match token {
        PatternToken::Single(value) => describe_text(value),
        PatternToken::Alts(alternatives) => describe_list(alternatives, |value| describe_text(value)),
    })
}

fn describe_pattern(rules: &[RuleRef]) -> String {
    let programs = describe_list(rules, |rule| describe_text(rule.program()));
    let args = rules.first().map_or(&[][..], |rule| &rule.pattern.rest);
    format!("programs {programs}; arguments {}", describe_args(args))
}

fn describe_rule_pattern(rule: &PrefixRule) -> String {
    format!(
        "program {}; arguments {}",
        describe_text(rule.program()),
        describe_args(&rule.pattern.rest)
    )
}


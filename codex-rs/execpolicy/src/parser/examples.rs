use starlark::values::Value;
use starlark::values::list::ListRef;
use starlark::values::list::UnpackList;

use crate::error::Error;
use crate::error::Result;
use crate::policy::MatchOptions;
use crate::policy::Policy;
use crate::rule::PatternToken;
use crate::rule::PrefixRule;
use crate::rule::RuleRef;

pub(super) fn parse_examples<'v>(examples: UnpackList<Value<'v>>) -> Result<Vec<Vec<String>>> {
    examples.items.into_iter().map(parse_example).collect()
}

fn parse_example<'v>(value: Value<'v>) -> Result<Vec<String>> {
    if let Some(raw) = value.unpack_str() {
        parse_string_example(raw)
    } else if let Some(list) = ListRef::from_value(value) {
        parse_list_example(list)
    } else {
        Err(Error::InvalidExample(format!(
            "example must be a string or list of strings (got {})",
            value.get_type()
        )))
    }
}

fn parse_string_example(raw: &str) -> Result<Vec<String>> {
    let tokens = shlex::split(raw).ok_or_else(|| {
        Error::InvalidExample("example string has invalid shell syntax".to_string())
    })?;

    if tokens.is_empty() {
        Err(Error::InvalidExample(
            "example cannot be an empty string".to_string(),
        ))
    } else {
        Ok(tokens)
    }
}

fn parse_list_example(list: &ListRef) -> Result<Vec<String>> {
    let tokens: Vec<String> = list
        .content()
        .iter()
        .map(|value| {
            value
                .unpack_str()
                .ok_or_else(|| {
                    Error::InvalidExample(format!(
                        "example tokens must be strings (got {})",
                        value.get_type()
                    ))
                })
                .map(str::to_string)
        })
        .collect::<Result<_>>()?;

    if tokens.is_empty() {
        Err(Error::InvalidExample(
            "example cannot be an empty list".to_string(),
        ))
    } else {
        Ok(tokens)
    }
}

/// Ensure that every positive example matches at least one rule in this declaration.
pub(super) fn validate_match_examples(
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
pub(super) fn validate_not_match_examples(
    policy: &Policy,
    not_matches: &[Vec<String>],
) -> Result<()> {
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

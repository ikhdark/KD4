//! Owns which starter prompts of a plugin are accepted.

use codex_app_server_protocol_types::PLUGIN_STARTER_PROMPT_MAX_COUNT;
use codex_app_server_protocol_types::PLUGIN_STARTER_PROMPT_MAX_LENGTH;
use serde::Deserialize;

const MAX_DEFAULT_PROMPT_COUNT: usize = PLUGIN_STARTER_PROMPT_MAX_COUNT as usize;

const MAX_DEFAULT_PROMPT_LEN: usize = PLUGIN_STARTER_PROMPT_MAX_LENGTH as usize;

#[derive(Debug)]
pub(super) enum RawPluginManifestDefaultPrompt {
    String(Result<String, InvalidDefaultPrompt>),
    List { prompts: Vec<String>, invalid: usize, overflow: bool },
    Invalid(&'static str),
}

impl<'de> Deserialize<'de> for RawPluginManifestDefaultPrompt {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PromptVisitor { list_allowed: true })
    }
}

struct PromptVisitor {
    list_allowed: bool,
}

struct StarterPromptItem(RawPluginManifestDefaultPrompt);

impl<'de> Deserialize<'de> for StarterPromptItem {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PromptVisitor { list_allowed: false }).map(Self)
    }
}

impl<'de> serde::de::Visitor<'de> for PromptVisitor {
    type Value = RawPluginManifestDefaultPrompt;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a starter prompt or an array of starter prompts")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::String(normalize_default_prompt(value)))
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if !self.list_allowed {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            return Ok(RawPluginManifestDefaultPrompt::Invalid("array"));
        }
        let mut prompts = Vec::with_capacity(MAX_DEFAULT_PROMPT_COUNT);
        let mut invalid = 0;
        while prompts.len() < MAX_DEFAULT_PROMPT_COUNT {
            let Some(StarterPromptItem(item)) = seq.next_element::<StarterPromptItem>()? else {
                return Ok(RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow: false });
            };
            if let RawPluginManifestDefaultPrompt::String(Ok(prompt)) = item {
                prompts.push(prompt);
            } else {
                invalid += 1;
            }
        }
        let overflow = seq.next_element::<serde::de::IgnoredAny>()?.is_some();
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow })
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
        Ok(RawPluginManifestDefaultPrompt::Invalid("object"))
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("boolean"))
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("number"))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(RawPluginManifestDefaultPrompt::Invalid("null"))
    }
}

pub(super) fn resolve_default_prompts(
    manifest_path: &str,
    value: Option<&RawPluginManifestDefaultPrompt>,
) -> Option<Vec<String>> {
    match value? {
        RawPluginManifestDefaultPrompt::String(Ok(prompt)) => Some(vec![prompt.clone()]),
        RawPluginManifestDefaultPrompt::String(Err(reason)) => {
            let message = match reason {
                InvalidDefaultPrompt::Empty => "prompt must not be empty".to_string(),
                InvalidDefaultPrompt::TooLong => format!("prompt must be at most {MAX_DEFAULT_PROMPT_LEN} characters"),
            };
            warn_invalid_default_prompt(manifest_path, "interface.defaultPrompt", &message);
            None
        }
        RawPluginManifestDefaultPrompt::List { prompts, invalid, overflow } => {
            if *invalid != 0 {
                tracing::warn!(target: super::LOG_TARGET, path = %manifest_path, invalid, "ignoring invalid interface.defaultPrompt entries");
            }
            if *overflow {
                warn_invalid_default_prompt(
                    manifest_path,
                    "interface.defaultPrompt",
                    &format!("maximum of {MAX_DEFAULT_PROMPT_COUNT} prompts is supported"),
                );
            }
            (!prompts.is_empty()).then(|| prompts.clone())
        }
        RawPluginManifestDefaultPrompt::Invalid(kind) => {
            warn_invalid_default_prompt(
                manifest_path,
                "interface.defaultPrompt",
                &format!("expected a string or array of strings, found {kind}"),
            );
            None
        }
    }
}

#[derive(Debug)]
pub(crate) enum InvalidDefaultPrompt {
    Empty,
    TooLong,
}

/// Collapses whitespace first, so the length limit counts what the user sees.
pub(crate) fn normalize_default_prompt(raw: &str) -> Result<String, InvalidDefaultPrompt> {
    let mut prompt = String::new();
    let mut remaining = MAX_DEFAULT_PROMPT_LEN;
    for word in raw.split_whitespace() {
        if !prompt.is_empty() {
            if remaining == 0 {
                return Err(InvalidDefaultPrompt::TooLong);
            }
            remaining -= 1;
            prompt.push(' ');
        }
        for ch in word.chars() {
            if remaining == 0 {
                return Err(InvalidDefaultPrompt::TooLong);
            }
            remaining -= 1;
            prompt.push(ch);
        }
    }
    if prompt.is_empty() {
        return Err(InvalidDefaultPrompt::Empty);
    }
    Ok(prompt)
}

fn warn_invalid_default_prompt(manifest_path: &str, field: &str, message: &str) {
    tracing::warn!(target: super::LOG_TARGET, path = %manifest_path, "ignoring {field}: {message}");
}

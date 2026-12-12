//! Context and output metadata for OpenAI models.

/// Remove the fine-tuning namespace before evaluating tokenizer, limits, and framing.
pub(crate) fn base_model_name(model: &str) -> &str {
    model
        .strip_prefix("ft:")
        .map_or(model, |rest| rest.split(':').next().unwrap_or(rest))
}

/// Published model limits. These values do not establish endpoint availability or tokenizer support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLimits {
    /// Combined input and output context window.
    pub context_window: usize,
    /// Separately published input cap, when known.
    pub max_input_tokens: Option<usize>,
    /// Published output cap (including reasoning tokens where applicable).
    pub max_output_tokens: usize,
}

/// Return published limits for a known model name or listed snapshot.
///
/// This intentionally does not infer limits from tokenizer prefixes. See
/// <https://platform.openai.com/docs/models> for the current model documentation.
pub fn get_model_limits(model: &str) -> Option<ModelLimits> {
    let (context_window, max_input_tokens, max_output_tokens) = match base_model_name(model) {
        // Historical preview aliases and output caps: OpenAI Cookbook's archived model docs.
        "gpt-4-turbo"
        | "gpt-4-turbo-2024-04-09"
        | "gpt-4-turbo-preview"
        | "gpt-4-0125-preview"
        | "gpt-4-1106-preview" => (128_000, None, 4_096),
        "gpt-3.5-turbo-instruct" => (4_096, None, 4_096),
        "babbage-002" | "davinci-002" => (16_384, None, 16_384),
        "gpt-5-chat-latest"
        | "gpt-5.1-chat-latest"
        | "gpt-5.2-chat-latest"
        | "gpt-5.3-chat-latest" => (128_000, None, 16_384),
        "gpt-5.5"
        | "gpt-5.5-2026-04-23"
        | "gpt-5.5-pro"
        | "gpt-5.5-pro-2026-04-23"
        | "gpt-5.4"
        | "gpt-5.4-2026-03-05"
        | "gpt-5.4-pro"
        | "gpt-5.4-pro-2026-03-05" => (1_050_000, None, 128_000),
        // <https://developers.openai.com/api/docs/models/gpt-6.2-astra> (2026-12-08).
        // <https://developers.openai.com/api/docs/models/gpt-6.3-astra> (2026-12-11).
        "gpt-6.2-astra" | "gpt-6.3-astra" => (1_050_000, Some(922_000), 128_000),
        "gpt-5.6-sol" => (1_050_000, Some(922_000), 128_000),
        "gpt-5"
        | "gpt-5-2025-08-07"
        | "gpt-5-mini"
        | "gpt-5-mini-2025-08-07"
        | "gpt-5-nano"
        | "gpt-5-nano-2025-08-07"
        | "gpt-5.4-mini"
        | "gpt-5.4-mini-2026-03-17"
        | "gpt-5.4-nano"
        | "gpt-5.4-nano-2026-03-17"
        | "gpt-5.3-codex" => (400_000, Some(272_000), 128_000),
        "gpt-5-codex" | "gpt-5.2-codex" => (400_000, Some(272_000), 128_000),
        "gpt-5-pro" | "gpt-5-pro-2025-10-06" => (400_000, None, 272_000),
        "gpt-5.1"
        | "gpt-5.1-2025-11-13"
        | "gpt-5.1-codex"
        | "gpt-5.1-codex-mini"
        | "gpt-5.2"
        | "gpt-5.2-2025-12-11"
        | "gpt-5.2-pro"
        | "gpt-5.2-pro-2025-12-11" => (400_000, None, 128_000),
        "gpt-4.1"
        | "gpt-4.1-2025-04-14"
        | "gpt-4.1-mini"
        | "gpt-4.1-mini-2025-04-14"
        | "gpt-4.1-nano"
        | "gpt-4.1-nano-2025-04-14" => (1_047_576, None, 32_768),
        "chatgpt-4o-latest"
        | "gpt-4o"
        | "gpt-4o-2024-08-06"
        | "gpt-4o-2024-11-20"
        | "gpt-4o-mini"
        | "gpt-4o-mini-2024-07-18"
        | "gpt-4.5-preview"
        | "gpt-4.5-preview-2025-02-27" => (128_000, None, 16_384),
        "gpt-3.5-turbo" | "gpt-3.5-turbo-0125" | "gpt-3.5-turbo-1106" => (16_385, None, 4_096),
        "gpt-4" | "gpt-4-0613" => (8_192, None, 8_192),
        "o1-mini" | "o1-mini-2024-09-12" => (128_000, None, 65_536),
        "o1-preview" | "o1-preview-2024-09-12" => (128_000, None, 32_768),
        "o1" | "o1-2024-12-17" | "o3" | "o3-2025-04-16" | "o3-mini" | "o3-mini-2025-01-31"
        | "o3-pro" | "o3-pro-2025-06-10" | "o4-mini" | "o4-mini-2025-04-16"
        | "codex-mini-latest" => (200_000, None, 100_000),
        _ => return None,
    };
    Some(ModelLimits {
        context_window,
        max_input_tokens,
        max_output_tokens,
    })
}

fn is_family(model: &str, prefix: &str) -> bool {
    model == prefix
        || model
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Return a published context window, or a compatibility estimate for select model families.
///
/// Context metadata covers only a subset of tokenizer names and does not imply a tokenizer or an
/// endpoint is available. Some entries have context metadata only, including the GPT-6 family
/// default and historical 4K GPT-3.5 Turbo snapshots. Use [`get_model_limits`] when you also
/// need a published output cap.
///
/// ```
/// use tiktoken_rs::model::get_context_size;
/// assert_eq!(get_context_size("gpt-4-32k"), Some(32_768));
/// ```
pub fn get_context_size(model: &str) -> Option<usize> {
    if let Some(limits) = get_model_limits(model) {
        return Some(limits.context_window);
    }
    let model = base_model_name(model);
    // These pre-16K snapshots have historical context metadata, but no
    // separately established output cap for the exact model-limit table.
    if matches!(model, "gpt-3.5-turbo-0301" | "gpt-3.5-turbo-0613") {
        return Some(4_096);
    }
    let families: &[(&[&str], usize)] = &[
        (&["gpt-5.4-mini", "gpt-5.4-nano"], 400_000),
        (&["gpt-5.3-codex-spark"], 128_000),
        (&["gpt-5.6-sol", "gpt-5.5", "gpt-5.4"], 1_050_000),
        (&["gpt-5.3", "gpt-5.2", "gpt-5.1", "gpt-5"], 400_000),
        (&["codex-mini", "o3", "o1", "o4-mini"], 200_000),
        (&["gpt-oss"], 131_072),
        (&["gpt-4.1"], 1_047_576),
        (
            &[
                "chatgpt-4o",
                "gpt-4o",
                "gpt-4.5",
                "gpt-4-turbo",
                "gpt-4-0125",
                "gpt-4-1106",
            ],
            128_000,
        ),
        (&["gpt-4-32k"], 32_768),
        (&["gpt-4"], 8_192),
        (&["gpt-3.5-turbo-instruct"], 4_096),
        (&["gpt-3.5-turbo", "gpt-3.5", "gpt-35-turbo"], 16_385),
        (&["text-davinci-002", "text-davinci-003"], 4_097),
        (&["code-cushman-001"], 2_048),
        (&["code-davinci-002"], 8_001),
        (&["text-embedding-ada-002"], 8_192),
    ];
    // GPT-6 minor versions also use dotted names, such as gpt-6.2-astra.
    if is_family(model, "gpt-6")
        || model.strip_prefix("gpt-6.").is_some_and(|rest| {
            let version = rest.split_once('-').map_or(rest, |(version, _)| version);
            version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
    {
        return Some(1_050_000);
    }
    if ["o1-mini", "o1-preview"]
        .iter()
        .any(|prefix| is_family(model, prefix))
    {
        return Some(128_000);
    }
    if [
        "ada",
        "babbage",
        "curie",
        "davinci",
        "text-ada-001",
        "text-babbage-001",
        "text-curie-001",
    ]
    .contains(&model)
    {
        return Some(2_049);
    }
    families.iter().find_map(|(prefixes, size)| {
        prefixes
            .iter()
            .any(|prefix| is_family(model, prefix))
            .then_some(*size)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_context_regressions() {
        for (model, expected) in [
            ("gpt-4-turbo", 128_000),
            ("gpt-4-turbo-2024-04-09", 128_000),
            ("gpt-3.5-turbo-instruct", 4_096),
            ("gpt-3.5-turbo-instruct-0914", 4_096),
            ("babbage-002", 16_384),
            ("davinci-002", 16_384),
            ("gpt-5-chat-latest", 128_000),
            ("gpt-5.1-chat-latest", 128_000),
            ("gpt-5.2-chat-latest", 128_000),
            ("gpt-5.3-chat-latest", 128_000),
            ("gpt-5.5", 1_050_000),
            ("gpt-5.5-2026-04-23", 1_050_000),
            ("gpt-5.6-sol", 1_050_000),
            ("gpt-5.4-mini", 400_000),
            ("gpt-5.3-codex-spark", 128_000),
            ("ft:gpt-4o-2024-08-06:org:id", 128_000),
            ("gpt-4-32k-0613", 32_768),
            ("gpt-6-astra", 1_050_000),
        ] {
            assert_eq!(get_context_size(model), Some(expected), "{model}");
        }
    }

    #[test]
    fn exact_limits_do_not_follow_tokenizer_inference() {
        assert_eq!(
            crate::tokenizer::get_tokenizer("gpt-50-made-up"),
            Some(crate::tokenizer::Tokenizer::O200kBase)
        );
        assert_eq!(get_context_size("gpt-50-made-up"), None);
        assert_eq!(get_context_size("o4-does-not-exist"), None);
        assert_eq!(get_model_limits("gpt-5-unlisted"), None);
        assert_eq!(get_model_limits("gpt-6-astra"), None);
        assert_eq!(crate::tokenizer::get_tokenizer("gpt-6-astra"), None);
        assert_eq!(
            get_model_limits("gpt-5.6-sol").unwrap().max_input_tokens,
            Some(922_000)
        );
    }
}

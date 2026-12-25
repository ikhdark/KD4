//! Owns the build identity recorded for this process.

pub(super) fn initial_harness_build_info() -> codex_protocol::protocol::SessionBuildInfo {
    let build = codex_utils_build_info::BuildInfo::current();
    codex_protocol::protocol::SessionBuildInfo {
        version: build.version.to_string(),
        commit: build.commit.to_string(),
        dirty: build.dirty.to_string(),
        profile: build.profile.to_string(),
        built: build.built.to_string(),
        executable_sha256: None,
        token_accounting: [
            (
                "local_input_estimate",
                "utf8_bytes_div4_ceil_v1",
                "complete_serialized_logical_prompt",
            ),
            (
                "logical_category_tokens",
                "utf8_bytes_div4_ceil_v1",
                "sum_of_independently_rounded_category_fragments",
            ),
            (
                "canonical_tool_tokens",
                "utf8_bytes_div4_ceil_v1",
                "canonical_tool_text_plus_nontext_estimates",
            ),
            (
                "model_facing_tool_tokens",
                "utf8_bytes_div4_ceil_v1",
                "rendered_model_packet_plus_nontext_estimates",
            ),
            (
                "projection_text_budget",
                "o200k_base_count_ordinary_v1",
                "rendered_text",
            ),
            (
                "provider_input_tokens",
                "provider_reported_tokenizer_unknown",
                "provider_request_input",
            ),
        ]
        .into_iter()
        .map(|(name, estimator, scope)| {
            (
                name.to_string(),
                codex_protocol::protocol::SessionTokenMeasurement {
                    estimator: estimator.to_string(),
                    scope: scope.to_string(),
                },
            )
        })
        .collect(),
    }
}

/// Current process identity, not the process that originally created a resumed
/// rollout. First use can hash the executable; call from a blocking worker.
pub fn current_harness_build_info() -> codex_protocol::protocol::SessionBuildInfo {
    static CURRENT: std::sync::LazyLock<codex_protocol::protocol::SessionBuildInfo> =
        std::sync::LazyLock::new(|| {
            let mut build = initial_harness_build_info();
            build.executable_sha256 =
                codex_utils_build_info::executable_identity_sha256().map(str::to_owned);
            build
        });
    CURRENT.clone()
}

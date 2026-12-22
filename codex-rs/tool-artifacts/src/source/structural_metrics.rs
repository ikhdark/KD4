//! Source-free structural diagnostics. Lookup success is not a delivery receipt.
use std::time::Instant;

pub(super) use codex_protocol::timing::observations::structural::StructuralObservation as Observation;
use codex_protocol::timing::observations::structural::record;
use sha2::{Digest, Sha256};

// StructuralObservation carries open protocol labels; keep local decisions
// on the producer's vocabulary without restricting other producers.
macro_rules! metric_codes {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        pub(super) enum $name { $($variant),+ }

        impl $name {
            pub(super) fn label(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
        }
    };
}

metric_codes!(Operation { Select => "select", Deferred => "deferred" });
metric_codes!(Mode {
    Cache => "cache",
    Full => "full",
    Incremental => "incremental",
    Markdown => "markdown",
    Toml => "toml",
});
metric_codes!(Limit {
    Deadline => "deadline",
    OutlineBytes => "outline_bytes",
    TomlBytes => "toml_bytes",
});
metric_codes!(CacheRejection {
    Recovery => "recovery",
    IndexSize => "index_size",
    IndexUnavailable => "index_unavailable",
});

pub(super) fn request(path: &str, hash: &str, bytes: usize, operation: Operation) -> Observation {
    let language = super::code_sections::source_language(path);
    let markdown = path.rsplit_once('.').is_some_and(|(_, ext)|
        ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"));
    let toml = super::toml_sections::supported(path);
    let mut observation = Observation {
        operation: Some(operation.label().into()),
        path_sha256: Some(hex::encode(Sha256::digest(path.as_bytes()))),
        source_sha256: Some(hash.to_owned()),
        source_bytes: Some(bytes as u64),
        cache_eligible: Some(language.is_some()),
        unsupported: Some(language.is_none() && !markdown && !toml),
        ..Default::default()
    };
    if let Some((name, grammar)) = language {
        observation.language = Some(name.into());
        observation.parser = Some("tree-sitter/kd4-0.27.2".into());
        observation.grammar = Some(format!("{name}/abi{}", grammar.abi_version()));
    } else if toml {
        observation.language = Some("TOML".into());
        observation.parser = Some("toml_edit".into());
    } else if markdown {
        observation.language = Some("Markdown".into());
        observation.parser = Some("pulldown-cmark".into());
    }
    observation
}

pub(super) fn finish(mut metrics: Observation, deadline: Instant) {
    if metrics.operation.as_deref() == Some(Operation::Select.label()) {
        metrics.ambiguous = Some(*metrics.ambiguous_count.get_or_insert(0) > 0);
        metrics.truncated.get_or_insert(false);
    }
    let expired = Instant::now() >= deadline && metrics.complete != Some(true);
    metrics.deadline = Some(expired);
    if expired {
        metrics.limit = Some(Limit::Deadline.label().into());
    }
    record(metrics);
}

//! Wire values shared by artifact producers, projection and recovery.

pub mod script_pages;

crate::wire_status!(PathStatus {
    Resolved => "resolved",
    InvalidPath => "invalid_path",
    NotFound => "not_found",
    AccessDenied => "access_denied",
    Unsupported => "unsupported",
    Error => "error",
});

crate::wire_status!(RetrievalAvailability {
    Available => "available",
    Pending => "pending",
    Unavailable => "unavailable",
    Unknown => "unknown",
});

crate::wire_status!(HistoricalAuthenticity {
    Authenticated => "authenticated",
    Unverified => "unverified",
});

// Structured query producers report exercise; the consumer verifies delivery.
crate::wire_status!(FeatureStatus {
    Verified => "verified",
    Regressed => "regressed",
    Indeterminate => "indeterminate",
    NotExercised => "not_exercised",
    ExercisedButUnverified => "exercised_but_unverified",
});

crate::wire_status!(SelectionStatus {
    Complete => "complete",
    Partial => "partial",
    Failed => "failed",
});

crate::wire_status!(ToolOutputSelectorStatus {
    Ok => "ok",
    SelectorTooLarge => "selector_too_large",
    AggregateOmitted => "aggregate_omitted",
    NotFound => "not_found",
    Invalid => "invalid",
});

crate::wire_status!(FreshnessStatus {
    Matches => "matches",
    Changed => "changed",
    Unknown => "unknown",
});

// Snapshot-specific uncertainty. Acquisition failures use the checksum owner's reasons.
crate::wire_status!(FreshnessReason {
    UnsupportedSource => "unsupported_source",
    SnapshotUnavailable => "snapshot_unavailable",
    RepresentationUnavailable => "representation_unavailable",
    SourceAttributionUnknown => "source_attribution_unknown",
});

// Only code parsers support enclosures. Markdown and TOML are section-only.
crate::wire_status!(StructuralExtension {
    Rs => "rs",
    Py => "py",
    Js => "js",
    Mjs => "mjs",
    Cjs => "cjs",
    Jsx => "jsx",
    Ts => "ts",
    Mts => "mts",
    Cts => "cts",
    Tsx => "tsx",
    Ps1 => "ps1",
    Psm1 => "psm1",
});

crate::wire_status!(EnclosureStatus {
    NotFound => "not_found",
    Ambiguous => "ambiguous",
    Incomplete => "incomplete",
});

crate::wire_status!(ReadIntent {
    Browse => "browse",
    Exact => "exact",
    Confined => "confined",
});

impl ReadIntent {
    pub fn permits_module_lookup(intent: Option<Self>) -> bool {
        matches!(intent, None | Some(Self::Browse))
    }
}

crate::wire_status!(ReadMode {
    ByteRanges => "byte_ranges",
    UnsupportedText => "unsupported_text",
    NotFound => "not_found",
});

crate::wire_status!(ClassificationKind {
    UnsupportedText => "unsupported_text",
    LikelyBinary => "likely_binary",
});

crate::wire_status!(ContinuationStopReason {
    Budget => "budget",
    PageLimit => "page_limit",
    Cancelled => "cancelled",
    IdentityDrift => "identity_drift",
    IncompleteOwnerResult => "incomplete_owner_result",
    EnrichmentUnavailable => "enrichment_unavailable",
    InvalidSelector => "invalid_selector",
    SelectorNotFound => "selector_not_found",
    PageReadError => "page_read_error",
    RepeatedSelector => "repeated_selector",
    NoProgress => "no_progress",
});

impl ToolOutputSelectorStatus {
    pub fn is_resumable(self) -> bool {
        self.stop_reason().is_none()
    }

    pub fn stop_reason(self) -> Option<ContinuationStopReason> {
        match self {
            Self::Invalid => Some(ContinuationStopReason::InvalidSelector),
            Self::NotFound => Some(ContinuationStopReason::SelectorNotFound),
            Self::Ok | Self::SelectorTooLarge | Self::AggregateOmitted => None,
        }
    }
}

impl ContinuationStopReason {
    pub fn is_limit(self) -> bool {
        matches!(self, Self::Budget | Self::PageLimit)
    }
}

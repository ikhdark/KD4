//! Owns the JSON rules for turn timing records.

use serde_json::Value;

pub(super) fn constrain_timing_contract(name: &str, schema: &mut Value) {
    use codex_protocol::protocol::TurnTimingExclusive;
    use codex_protocol::protocol::TurnTimingGenerationPurpose;
    use serde_json::json;
    use std::sync::LazyLock;

    // Derive the vocabulary from the exclusive bucket fields. The wire name
    // used in intervals omits the bucket's duration-unit suffix.
    static PHASE_NAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
        schemars::schema_for!(TurnTimingExclusive)
            .schema
            .object
            .unwrap_or_else(|| unreachable!("exclusive timing buckets are an object"))
            .properties
            .keys()
            .map(|name| name.strip_suffix("Ns").unwrap_or_else(|| unreachable!("exclusive bucket ends in Ns")).to_owned())
            .collect()
    });
    static PURPOSE_COUNT: LazyLock<usize> = LazyLock::new(|| {
        schemars::schema_for!(TurnTimingGenerationPurpose)
            .schema
            .enum_values
            .unwrap_or_else(|| unreachable!("timing generation purposes have a finite wire enum"))
            .len()
    });

    match name {
        "TurnTimingActivityInterval" => {
            schema["properties"]["phase"]["enum"] = json!(&*PHASE_NAMES);
        }
        "TurnTimingActivitySummary" => {
            schema["properties"]["exclusiveNs"]["propertyNames"] = json!({"enum": &*PHASE_NAMES});
            schema["properties"]["unionsNs"]["propertyNames"] = json!({"enum": [
                "modelActive", "toolActive", "processInFlight", "interactiveWait",
                "compaction", "planning", "modelProcessOverlap", "modelToolOverlap"
            ]});
        }
        "TurnTimingCounters" => {
            schema["properties"]["purposeAggregates"]["maxItems"] = json!(*PURPOSE_COUNT);
        }
        "TurnTimingToolClosure" => {
            // Draft-07 can rule out absent/zero counts, but cannot compare
            // counts to acceptedCount. The measured ledger reconciles each call.
            schema["allOf"] = json!([
                {
                    "if": {
                        "required": ["measurementAvailable"],
                        "properties": {"measurementAvailable": {"const": false}}
                    },
                    "then": {"properties": {"complete": {"const": false}}}
                },
                {
                    "if": {
                        "required": ["acceptedCount", "complete"],
                        "properties": {
                            "acceptedCount": {"minimum": 1},
                            "complete": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["timingPairedCount", "terminalCount", "persistedCount"],
                        "properties": {
                            "timingPairedCount": {"minimum": 1},
                            "terminalCount": {"minimum": 1},
                            "persistedCount": {"minimum": 1},
                            "duplicateCallIdCount": {"const": 0},
                            "duplicateAcceptanceCount": {"const": 0},
                            "duplicateTimingCount": {"const": 0},
                            "duplicatePersistenceCount": {"const": 0},
                            "orphanTimingCount": {"const": 0},
                            "orphanPersistenceCount": {"const": 0},
                            "overflowCount": {"const": 0},
                            "unresolvedCalls": {"maxItems": 0},
                            "orphanCalls": {"maxItems": 0}
                        }
                    }
                }
            ]);
        }
        _ => {}
    }
}

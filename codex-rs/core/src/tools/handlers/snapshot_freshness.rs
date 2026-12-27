use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::artifact::FreshnessReason;
use codex_protocol::artifact::FreshnessStatus;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::context_manager::ContextManager;
use crate::tool_history::EvidenceAttribution;
use crate::tool_history::ReadStatusQuery;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::checksum_file::ChecksumFailureReason;
use crate::tools::handlers::checksum_file::FileChecksum;
use crate::tools::handlers::checksum_file::checksum_source;
use crate::tools::handlers::checksum_file::is_sha256_hex;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::handlers::function_arguments_required;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

const FRESHNESS_IDENTITY_REQUIRED: &str =
    "provide a nonempty path and exactly one of source_sha256 or snapshot_id";
const SNAPSHOT_FRESHNESS_PATH_DESCRIPTION: &str = "Original file path in the selected environment.";
const SNAPSHOT_FRESHNESS_SOURCE_SHA256_DESCRIPTION: &str =
    "Whole raw-file SHA-256, 64 hex characters; not a rendered-text or decoded-representation hash. Mutually exclusive with snapshot_id.";
const SNAPSHOT_FRESHNESS_SNAPSHOT_ID_DESCRIPTION: &str =
    "Exact snapshot_id returned by inspect_files/read_history for this path and environment. Missing history remains unknown.";
const SNAPSHOT_FRESHNESS_CHECKS_DESCRIPTION: &str =
    "1–32 independent checks, in input order. Mutually exclusive with all single-file fields. Invalid identities return unknown without losing successful siblings.";
const SNAPSHOT_FRESHNESS_DESCRIPTION: &str = concat!(
    "Check current raw file bytes against an existing snapshot identity without redisplaying or retaining content. ",
    "Supply single-file fields or checks (1–32); each item needs exactly one of source_sha256 or snapshot_id. ",
    "Independent ordered matches/changed/unknown outcomes share one checksum acquisition per resolved environment/path within this call, even with different expected hashes. ",
    "Acquisition is bounded (at most 4 paths in flight; intervals may overlap), not an atomic workspace snapshot. ",
    "Source identity and UTC observation intervals are recorded; duplicate results retain the original interval, not a later freshness claim. ",
    "Reuses the inspect_files/checksum operation's authorized revision-guarded streaming SHA-256, including large/binary files: size/mtime alone never prove freshness. ",
    "Unavailable/denied/unstable sources, missing/ambiguous attribution and unsupported backends remain unknown. ",
    "HTML snapshot IDs are unknown, as is a mismatching hash that may identify rendered HTML or decoded UTF-16 text rather than raw bytes. ",
    "Host/Git locators are not current filesystem sources. ",
    "A match is point-in-time content equality, not acquisition/semantic coverage or a continuing guarantee. ",
    "Never reruns a producer or refreshes historical snapshots.",
);

pub(crate) struct CheckSnapshotFreshnessHandler;

const MAX_CHECKS: usize = 32;
// Distinct paths hashed at once within one call. Unmeasured; sized below the
// eight-wide metadata and hydration fan-outs because each slot streams a
// whole file of any size.
const MAX_CONCURRENT_ACQUISITIONS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckInput {
    path: String,
    source_sha256: Option<String>,
    snapshot_id: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum Uncertainty {
    Snapshot(FreshnessReason),
    Checksum(ChecksumFailureReason),
}

impl From<FreshnessReason> for Uncertainty {
    fn from(reason: FreshnessReason) -> Self {
        Self::Snapshot(reason)
    }
}

impl From<ChecksumFailureReason> for Uncertainty {
    fn from(reason: ChecksumFailureReason) -> Self {
        Self::Checksum(reason)
    }
}

struct Observation {
    checksum: Result<FileChecksum, ChecksumFailureReason>,
    check_started_at: String,
    observed_at: String,
}

// Invocation-local only. A bounded number of distinct paths are hashed at once
// to limit filesystem contention. Every acquisition stays a future of this
// handler, never a spawned task, which keeps cancellation/task lifetime with
// the existing checksum owner. Different expected identities still share one
// authorized read of the same bound path.
type Observations = BTreeMap<(String, String), Observation>;

/// A check whose expected identity is resolved and whose outcome now depends
/// only on the observation of its path.
struct PendingCheck {
    args: CheckInput,
    value: serde_json::Value,
    started: chrono::DateTime<chrono::Utc>,
    key: (String, String),
    paths: [PathBuf; 1],
    expected: String,
}

enum Check {
    Settled(serde_json::Value),
    Pending(Box<PendingCheck>),
}

impl CheckInput {
    fn normalize(&mut self) -> Result<(), &'static str> {
        if self.path.trim().is_empty() || self.source_sha256.is_some() == self.snapshot_id.is_some()
        {
            return Err(FRESHNESS_IDENTITY_REQUIRED);
        }
        for hash in [&mut self.source_sha256, &mut self.snapshot_id]
            .into_iter()
            .flatten()
        {
            if !is_sha256_hex(hash) {
                return Err("snapshot identity must be a 64-character hexadecimal SHA-256");
            }
            hash.make_ascii_lowercase();
        }
        Ok(())
    }
}

impl ToolExecutor<ToolInvocation> for CheckSnapshotFreshnessHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("check_snapshot_freshness")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        let fields = BTreeMap::from([
            ("path".into(), JsonSchema::string(Some(SNAPSHOT_FRESHNESS_PATH_DESCRIPTION.into()))),
            ("source_sha256".into(), JsonSchema::string(Some(SNAPSHOT_FRESHNESS_SOURCE_SHA256_DESCRIPTION.into()))),
            ("snapshot_id".into(), JsonSchema::string(Some(SNAPSHOT_FRESHNESS_SNAPSHOT_ID_DESCRIPTION.into()))),
        ]);
        let mut properties = fields.clone();
        properties.insert("checks".into(), JsonSchema {
            min_items: Some(1), max_items: Some(MAX_CHECKS as u64),
            ..JsonSchema::array(JsonSchema::object(fields, Some(vec!["path".into()]), Some(false.into())),
                Some(SNAPSHOT_FRESHNESS_CHECKS_DESCRIPTION.into()))
        });
        let outcome = json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "path":{"type":"string"}, "environment_id":{"type":"string"},
                "canonical_uri":{"type":"string"},
                "snapshot_id":{"type":"string"}, "source_sha256":{"type":"string"},
                "status":{"type":"string","enum":FreshnessStatus::ALL},
                "reason":{"type":"string"}, "input_index":{"type":"integer","minimum":0},
                "checked_sha256":{"type":"string"}, "bytes_hashed":{"type":"integer","minimum":0},
                "source_identity":{"type":"string"},
                "check_started_at":{"type":"string"}, "observed_at":{"type":"string"}
            },
            "required":["path","status","reason","check_started_at","observed_at"]
        });
        ToolSpec::Function(ResponsesApiTool {
            name: "check_snapshot_freshness".into(),
            description: SNAPSHOT_FRESHNESS_DESCRIPTION.into(),
            strict: false, defer_loading: None,
            parameters: JsonSchema::object(properties, None, Some(false.into())),
            output_schema: Some(json!({"oneOf":[outcome, {
                "type":"object","additionalProperties":false,
                "properties":{
                    "results":{"type":"array","minItems":1,"maxItems":MAX_CHECKS,"items":outcome},
                    "coherent_snapshot_verified":{"const":false}
                    ,"checksum_acquisitions":{"type":"integer","minimum":0,"maximum":MAX_CHECKS}
                },
                "required":["results","coherent_snapshot_verified","checksum_acquisitions"]
            }]}).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let checked = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(function_arguments_required("check_snapshot_freshness")));
            };
            let mut raw: serde_json::Value = parse_arguments(arguments)?;
            let checks = raw
                .as_object_mut()
                .and_then(|fields| fields.remove("checks"));
            let batch = checks.is_some();
            let inputs = if let Some(checks) = checks {
                let checks = checks
                    .as_array()
                    .filter(|checks| (1..=MAX_CHECKS).contains(&checks.len()))
                    .ok_or_else(|| {
                        FunctionCallError::RespondToModel("checks requires 1–32 items".into())
                    })?;
                if raw.as_object().is_none_or(|fields| !fields.is_empty()) {
                    return Err(FunctionCallError::RespondToModel(
                        "checks cannot be combined with single-file fields".into(),
                    ));
                }
                checks.clone()
            } else {
                vec![raw]
            };
            let invocation = &invocation;
            // Expected identities resolve first, in input order and without
            // hashing; a failure there settles its check with no acquisition.
            let mut recorded = None;
            let mut checks = Vec::with_capacity(inputs.len());
            for input in inputs {
                let parsed = serde_json::from_value::<CheckInput>(input.clone())
                    .map_err(|_| "invalid_check_fields")
                    .and_then(|mut args| {
                        args.normalize()?;
                        Ok(args)
                    });
                checks.push(match parsed {
                    Ok(args) => resolve(invocation, args, &mut recorded).await,
                    Err(reason) if batch => Check::Settled(json!({
                        "path":input["path"].as_str().unwrap_or(""), "status":FreshnessStatus::Unknown, "reason":reason,
                        "check_started_at":chrono::Utc::now().to_rfc3339(),
                        "observed_at":chrono::Utc::now().to_rfc3339(),
                    })),
                    Err(reason) => return Err(FunctionCallError::RespondToModel(reason.into())),
                });
            }
            // A history view held across the reads below would make a
            // concurrent history write copy what it shares.
            drop(recorded);
            // One acquisition per resolved environment/path, admitted in
            // first-use order under the first resolved spelling of that path.
            let mut acquisitions: Vec<((String, String), String)> = Vec::new();
            for check in &checks {
                if let Check::Pending(pending) = check
                    && !acquisitions.iter().any(|(key, _)| *key == pending.key)
                {
                    acquisitions.push((pending.key.clone(), pending.args.path.clone()));
                }
            }
            // A slot refills as soon as its read settles, so one large file
            // does not hold back the paths queued behind it.
            let observations: Observations = futures::stream::iter(acquisitions)
                .map(|(key, path)| async move {
                    // A cancelled call starts no further acquisitions.
                    if invocation.cancellation_token.is_cancelled() {
                        return None;
                    }
                    let check_started_at = chrono::Utc::now().to_rfc3339();
                    let checksum = checksum_source(invocation, &path)
                        .await
                        .map_err(|failure| failure.reason);
                    Some((
                        key,
                        Observation {
                            checksum,
                            check_started_at,
                            observed_at: chrono::Utc::now().to_rfc3339(),
                        },
                    ))
                })
                .buffer_unordered(MAX_CONCURRENT_ACQUISITIONS)
                .filter_map(std::future::ready)
                .collect()
                .await;
            let mut current = None;
            let mut results = Vec::with_capacity(checks.len());
            for (index, check) in checks.into_iter().enumerate() {
                let mut value = match check {
                    Check::Settled(value) => value,
                    Check::Pending(pending) => {
                        conclude(invocation, *pending, &observations, &mut current).await
                    }
                };
                if batch {
                    value["input_index"] = json!(index);
                }
                results.push(value);
            }
            let value = if batch {
                json!({"results":results,"coherent_snapshot_verified":false,"checksum_acquisitions":observations.len()})
            } else {
                results.remove(0)
            };
            let result = JsonToolOutput::new(value);
            crate::tools::context::ensure_exact_model_delivery(&result, invocation)?;
            Ok(boxed_tool_output(result))
        };
        // Checksums and history reads only observe; a legacy failure leaves no
        // effects to recover.
        Box::pin(async move {
            checked
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

/// One read-history view serves the lookups of a phase, which run back to back
/// in memory: a view per lookup would only repeat the session-state lock.
async fn shared_history<'a>(
    invocation: &ToolInvocation,
    view: &'a mut Option<ContextManager>,
) -> &'a ContextManager {
    let history = match view.take() {
        Some(history) => history,
        None => invocation.session.clone_history().await,
    };
    view.insert(history)
}

fn unknown(
    mut value: serde_json::Value,
    reason: Uncertainty,
    started: chrono::DateTime<chrono::Utc>,
) -> serde_json::Value {
    value["reason"] = json!(reason);
    if value.get("observed_at").is_none() {
        value["check_started_at"] = json!(started.to_rfc3339());
        value["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    }
    value
}

/// Resolve what one check expects before any path is hashed.
async fn resolve(
    invocation: &ToolInvocation,
    args: CheckInput,
    recorded: &mut Option<ContextManager>,
) -> Check {
    let started = chrono::Utc::now();
    let mut value = json!({
        "path":args.path, "status":FreshnessStatus::Unknown, "reason":ChecksumFailureReason::SourceUnavailable,
    });
    if let Some(id) = &args.snapshot_id {
        value["snapshot_id"] = json!(id);
    }
    if let Some(hash) = &args.source_sha256 {
        value["source_sha256"] = json!(hash);
    }
    let result = if invocation.cancellation_token.is_cancelled() {
        Err(ChecksumFailureReason::Cancelled.into())
    } else if super::read_file::is_host_locator(&args.path) || args.path.starts_with("git:") {
        Err(FreshnessReason::UnsupportedSource.into())
    } else {
        expected_identity(invocation, &args, &mut value, recorded).await
    };
    match result {
        Ok((key, paths, expected)) => Check::Pending(Box::new(PendingCheck {
            args,
            value,
            started,
            key,
            paths,
            expected,
        })),
        Err(reason) => Check::Settled(unknown(value, reason, started)),
    }
}

async fn expected_identity(
    invocation: &ToolInvocation,
    args: &CheckInput,
    value: &mut serde_json::Value,
    recorded: &mut Option<ContextManager>,
) -> Result<((String, String), [PathBuf; 1], String), Uncertainty> {
    let environment = wait_for_tool_environment(
        &invocation.step_context.environments,
        &invocation.cancellation_token,
    )
    .await
    .map_err(|_| ChecksumFailureReason::EnvironmentUnavailable)?
    .ok_or(ChecksumFailureReason::EnvironmentUnavailable)?;
    value["environment_id"] = json!(environment.environment_id);
    let path = environment
        .cwd()
        .join(&args.path)
        .map_err(|_| ChecksumFailureReason::SourceUnavailable)?;
    value["canonical_uri"] = json!(path.to_string());
    let paths = [PathBuf::from(path.inferred_native_path_string())];
    let expected = if let Some(id) = &args.snapshot_id {
        // A snapshot ID is a digest of its recorded identity, source hash
        // included, so any view that holds the record resolves it the same.
        let history = shared_history(invocation, recorded).await;
        let status = history.read_status_page(
            &paths,
            Some(&environment.environment_id),
            &ReadStatusQuery {
                snapshot_id: Some(id.clone()),
                ..Default::default()
            },
        );
        let snapshot = status["paths"][0]["snapshots"]
            .as_array()
            .filter(|snapshots| snapshots.len() == 1)
            .and_then(|snapshots| snapshots.first())
            .ok_or(FreshnessReason::SnapshotUnavailable)?;
        if snapshot["source_attribution"] != EvidenceAttribution::Recorded.as_str()
            || snapshot["environment_id"] != environment.environment_id
            || snapshot["canonical_uri"] != path.to_string()
        {
            return Err(FreshnessReason::SourceAttributionUnknown.into());
        }
        if html_path(&args.path) {
            return Err(FreshnessReason::RepresentationUnavailable.into());
        }
        snapshot["source_sha256"]
            .as_str()
            .ok_or(FreshnessReason::SnapshotUnavailable)?
            .to_owned()
    } else {
        args.source_sha256.clone().ok_or(FreshnessReason::SnapshotUnavailable)?
    };
    value["source_sha256"] = json!(expected);
    let key = (environment.environment_id.clone(), path.to_string());
    Ok((key, paths, expected))
}

/// Compare one resolved check with the observation of its path.
async fn conclude(
    invocation: &ToolInvocation,
    pending: PendingCheck,
    observations: &Observations,
    current: &mut Option<ContextManager>,
) -> serde_json::Value {
    let PendingCheck {
        args,
        mut value,
        started,
        key,
        paths,
        expected,
    } = pending;
    let compared: Result<(), Uncertainty> = async {
        // Only a call cancelled before this path's turn leaves it unobserved.
        let observation = observations.get(&key).ok_or_else(|| {
            if invocation.cancellation_token.is_cancelled() {
                ChecksumFailureReason::Cancelled
            } else {
                ChecksumFailureReason::SourceUnavailable
            }
        })?;
        // Failures and outcome-specific uncertainty still use the acquisition interval.
        value["check_started_at"] = json!(observation.check_started_at);
        value["observed_at"] = json!(observation.observed_at);
        let checksum = observation.checksum.as_ref().map_err(|reason| *reason)?;
        if invocation.cancellation_token.is_cancelled() {
            return Err(ChecksumFailureReason::Cancelled.into());
        }
        let matches = checksum.sha256 == expected;
        // Rendered HTML and decoded UTF-16 canonical hashes are not raw-file
        // identities. A mismatch cannot establish a change in those representations.
        if !matches && args.snapshot_id.is_none() {
            if html_path(&args.path) {
                return Err(FreshnessReason::RepresentationUnavailable.into());
            }
            // Taken after every acquisition, so never older than a view
            // taken right after this path's own read.
            let status = shared_history(invocation, current).await.read_status_page(
                &paths,
                Some(&key.0),
                &ReadStatusQuery {
                    canonical_sha256: Some(expected.clone()),
                    ..Default::default()
                },
            );
            if status["paths"][0]["snapshots"]
                .as_array()
                .is_some_and(|snapshots| {
                    snapshots
                        .iter()
                        .any(|snapshot| snapshot["source_sha256"] != expected)
                })
            {
                return Err(FreshnessReason::RepresentationUnavailable.into());
            }
        }
        let (status, reason) = if matches {
            (FreshnessStatus::Matches, "content_hash_matches")
        } else {
            (FreshnessStatus::Changed, "content_hash_changed")
        };
        value["status"] = json!(status);
        value["reason"] = json!(reason);
        value["checked_sha256"] = json!(checksum.sha256);
        value["bytes_hashed"] = json!(checksum.bytes_hashed);
        value["source_identity"] = json!(checksum.source_identity);
        Ok(())
    }
    .await;
    match compared {
        Ok(()) => value,
        Err(reason) => unknown(value, reason, started),
    }
}

/// Default reads of HTML outside the workspace may identify rendered text.
fn html_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
}

impl CoreToolRuntime for CheckSnapshotFreshnessHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}

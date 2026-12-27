//! Owns first-touch nested instruction admission for verified native patch endpoints.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use codex_conversation::instruction_snapshot::instruction_recovery;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_utils_path_uri::PathUri;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::config::Config;
use crate::session::turn_context::TurnEnvironment;

use super::discovery::MAX_CONCURRENT_DIRECTORY_SEARCHES;
use super::discovery::find_candidate;
use super::discovery::owned_candidate_filenames;
use super::discovery::rediscover_nested_scope;
use super::nested::NestedGuidance;
use super::nested::NestedObservation;
use super::nested::NestedOwner;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const PATCH_GUIDANCE_PENDING: &str =
    "apply_patch did not start: applicable nested project instructions were not observed by the request that authored this patch.";
const PATCH_GUIDANCE_UNAVAILABLE: &str =
    "apply_patch did not start: the applicable nested project instruction scope could not be established.";
const PATCH_GUIDANCE_CANCELLED: &str =
    "apply_patch cancelled during the nested project instruction lookup; no patch mutation started.";
const FRESH_PATCH: &str =
    "Wait for the next model request to receive the applicable guidance, follow any recovery notice, and reconsider a fresh guarded patch. Do not replay automatically.";
const SCOPE_RECOVERY: &str =
    "Recover the applicable instruction scope before resubmitting affected work.";

enum Inspection {
    Clear,
    NeedsDelivery,
    Unavailable,
}

impl NestedGuidance {
    pub(crate) async fn check_patch(
        &self,
        config: &Config,
        environment: &TurnEnvironment,
        observed: &NestedObservation,
        paths: &[PathUri],
        cancellation: &CancellationToken,
        root_markers: impl FnOnce() -> Arc<[String]> + Send,
    ) -> Result<(), FunctionCallError> {
        if config.project_doc_max_bytes == 0 {
            return Ok(());
        }
        // The patch owner supplies both requested spellings and their verified
        // continuity targets. Do not interpret the outer Code Mode or shell text.
        let directories = paths
            .iter()
            .filter_map(|path| path.to_abs_path().ok()?.parent())
            .filter(|parent| !environment.native_cwd().as_path().starts_with(parent.as_path()))
            .collect::<BTreeSet<_>>();
        if directories.is_empty() {
            return Ok(());
        }

        let owner = NestedOwner::capture(environment);
        let inspect = async {
            let scope = if let Some(scope) = &observed.scope
                && scope.owner == owner
            {
                Arc::clone(scope)
            } else {
                let markers = root_markers();
                let Ok(scope) = rediscover_nested_scope(config, environment, &markers).await else {
                    return Inspection::Unavailable;
                };
                Arc::new(scope)
            };
            let live = self.known_for_patch(&scope);
            let mut unknown = BTreeSet::new();
            for directory in &directories {
                for ancestor in scope.uncovered_chain(directory).await {
                    // Only the authoring request can grant positive coverage.
                    // Live state may invalidate it, but a sibling read cannot grant it.
                    if !observed.applies_to(&scope)
                        || !observed.known.contains(&ancestor)
                        || !live.contains(&ancestor)
                    {
                        unknown.insert(ancestor);
                    }
                }
            }
            if unknown.is_empty() {
                return Inspection::Clear;
            }
            let names: Arc<[String]> = owned_candidate_filenames(config).into();
            let mut lookups = futures::stream::iter(unknown)
                .map(|directory| {
                    let filesystem = Arc::clone(&scope.filesystem);
                    let names = Arc::clone(&names);
                    async move { find_candidate(filesystem.as_ref(), &names, &directory).await }
                })
                .buffered(MAX_CONCURRENT_DIRECTORY_SEARCHES);
            while let Some(found) = lookups.next().await {
                match found {
                    Ok(None) => {}
                    Ok(Some(_)) => return Inspection::NeedsDelivery,
                    Err(_) => return Inspection::Unavailable,
                }
            }
            Inspection::Clear
        };

        let inspection = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                return Err(FunctionCallError::structured(ToolFailure::no_effects(
                    ToolFailureCode::Cancelled,
                    PATCH_GUIDANCE_CANCELLED,
                )));
            }
            result = tokio::time::timeout(LOOKUP_TIMEOUT, inspect) => {
                result.unwrap_or(Inspection::Unavailable)
            }
        };
        let (message, next) = match inspection {
            Inspection::Clear => return Ok(()),
            Inspection::NeedsDelivery => (PATCH_GUIDANCE_PENDING, FRESH_PATCH.to_owned()),
            Inspection::Unavailable => (PATCH_GUIDANCE_UNAVAILABLE, instruction_recovery(SCOPE_RECOVERY)),
        };
        self.note_patch_directories(owner, directories);
        let mut failure = ToolFailure::handler_refusal(
            ToolFailureCode::StaleInput,
            message,
            "nested_project_instructions",
        );
        failure.safe_next_actions.push(next);
        Err(FunctionCallError::structured(failure))
    }
}

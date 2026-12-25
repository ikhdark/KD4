//! Owns the upgrade of artifact directories recorded without their members.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use serde_json::value::RawValue;

use crate::tool_history::ArtifactOrigin;
use crate::tool_history::ToolHistoryState;
use crate::tool_history::retention::DirectoryKind;
use crate::tool_history::retention::interrupted_input_members;
use crate::tool_history::sha256;

pub(in crate::tool_history::persistence) async fn hydrate_legacy_artifact_directories(
    home: &Path,
    thread: &str,
    state: &mut ToolHistoryState,
) {
    let directories = state
        .internal_artifact_origins
        .iter()
        .filter(|(id, _)| !state.artifact_directory_members.contains_key(*id))
        .filter_map(|(id, ArtifactOrigin(source, bytes, sha, _))| {
            Some((id.clone(), *bytes, sha.clone(), DirectoryKind::for_origin(source)?))
        })
        .collect::<Vec<_>>();
    // Tiny directories are cheaper to parse inline. Limit the number of
    // large owned snapshots in flight across concurrent loads as well as
    // processing only one directory at a time within each load.
    const BLOCKING_HYDRATION_MIN_BYTES: u64 = 64 * 1024;
    static LARGE_LEGACY_HYDRATIONS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

    for (id, expected_bytes, expected_sha, kind) in directories {
        let permit = if expected_bytes >= BLOCKING_HYDRATION_MIN_BYTES {
            let Ok(permit) = LARGE_LEGACY_HYDRATIONS.acquire().await else {
                return;
            };
            Some(permit)
        } else {
            None
        };
        let Ok(bytes) = codex_tool_artifacts::read_complete_canonical_snapshot(
            home,
            thread,
            &id,
            usize::try_from(expected_bytes).unwrap_or(0),
        )
        .await
        else {
            continue;
        };
        let members = if let Some(permit) = permit {
            tokio::task::spawn_blocking(move || {
                // Keep the permit with the work if the loading task is dropped.
                let _permit = permit;
                legacy_artifact_directory_members(&bytes, expected_bytes, &expected_sha, kind)
            })
            .await
            .ok()
            .flatten()
        } else {
            legacy_artifact_directory_members(&bytes, expected_bytes, &expected_sha, kind)
        };
        if let Some(members) = members {
            state.artifact_directory_members.insert(id, members);
        }
    }
}

fn legacy_artifact_directory_members(
    bytes: &[u8],
    expected_bytes: u64,
    expected_sha: &str,
    kind: DirectoryKind,
) -> Option<BTreeSet<String>> {
    if bytes.len() as u64 != expected_bytes || sha256(bytes) != expected_sha {
        return None;
    }

    // Read only the member IDs. Borrow the directory and pin values so large
    // nested metadata isn't materialized as a second owned JSON tree. Map
    // decoding retains the prior last-field-wins and per-pin skip behavior.
    let directory = serde_json::from_slice::<BTreeMap<String, &RawValue>>(bytes).ok()?;
    let items = directory.get("items")?.get();
    if matches!(kind, DirectoryKind::InterruptedInput) {
        let archive = serde_json::from_str::<BTreeMap<String, &RawValue>>(items).ok()?;
        let context = serde_json::from_str(archive.get("additional_context")?.get()).ok()?;
        return Some(interrupted_input_members(&context));
    }
    let items = serde_json::from_str::<Vec<&RawValue>>(items).ok()?;
    Some(
        items
            .into_iter()
            .filter_map(|pin| {
                let fields =
                    serde_json::from_str::<BTreeMap<String, &RawValue>>(pin.get()).ok()?;
                serde_json::from_str::<String>(fields.get("artifact_id")?.get()).ok()
            })
            .collect(),
    )
}

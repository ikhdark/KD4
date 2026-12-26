//! Owns extending a submitted patch with guarded reference repairs.

use std::collections::BTreeSet;
use std::fmt::Write;

use codex_apply_patch::ADD_FILE_MARKER;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::CHANGE_CONTEXT_MARKER;
use codex_apply_patch::COUNTED_REPLACE_FORM;
use codex_apply_patch::DELETE_FILE_MARKER;
use codex_apply_patch::END_PATCH_MARKER;
use codex_apply_patch::EXPECT_MARKER;
use codex_apply_patch::GUARD_ENDPOINT_FIELD;
use codex_apply_patch::GUARD_FILE_MARKER;
use codex_apply_patch::SourceHashRef;
use codex_apply_patch::UPDATE_FILE_MARKER;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;

use crate::session::turn_context::TurnEnvironment;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;
use super::checkout::Checkout;
use super::checkout::portable_relative;
use super::checkout::relative_path;
use super::inventory;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    pub(super) path: String,
    pub(super) source_sha256: String,
    pub(super) changes: Vec<Replacement>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Replacement {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) count: usize,
}

const INVALID_REPAIR_ENDPOINT: &str = "invalid repair endpoint";

const REPAIR_ENCODING_FAILED: &str = "cannot encode repair patch";

pub(super) async fn authorize_edit_endpoints<'a>(
    action: &ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    checkout: &Checkout,
    paths: impl Iterator<Item = &'a str>,
) -> Result<Vec<PathUri>, &'static str> {
    let root = checkout.root.as_path();
    let policy = ctx.turn.file_system_sandbox_policy();
    let permission_cwd = environment.native_cwd();
    let write_access = policy.prepare_access_with_cwd(permission_cwd.as_path());
    let fs = environment.environment.get_filesystem();
    let case = inventory::CaseKeys::new(root);
    let mut seen = action.changes().keys().filter_map(|path| relative_path(root, path))
        .chain(action.revision_guards().iter().filter_map(|guard| {
            let endpoint = action.cwd.join(guard.path.to_str()?).ok()?;
            relative_path(root, &endpoint)
        }))
        .map(|path| case.path(&path))
        .collect::<BTreeSet<_>>();
    let mut endpoints = Vec::new();
    for path in paths {
        if !portable_relative(path)
            || inventory::is_historical(path)
            || !seen.insert(case.path(path))
        {
            return Err("invalid repair endpoint or source guard");
        }
        let target = AbsolutePathBuf::from_absolute_path(root.join(path))
            .map_err(|_| INVALID_REPAIR_ENDPOINT)?;
        let target_uri = PathUri::from_abs_path(&target);
        if !write_access.can_write_path(target.as_path())
            || target.parent().is_none_or(|parent| !write_access.can_write_path(parent.as_path()))
            || fs.canonicalize(&target_uri).await.ok().as_ref() != Some(&target_uri)
        {
            return Err("a repair endpoint lacks write authority or resolves elsewhere");
        }
        endpoints.push(target_uri);
    }
    checkout.validate_endpoints(endpoints.clone()).await?;
    if !ApplyPatchRuntime::automatic_updates_authorized(ctx, endpoints.clone()).await {
        return Err("repair endpoints are outside the active assignment");
    }
    Ok(endpoints)
}

pub(super) async fn append_edits(
    action: &ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    checkout: &Checkout,
    edits: Vec<Edit>,
) -> Result<ApplyPatchAction, &'static str> {
    let fs = environment.environment.get_filesystem();
    let mut guards = String::new();
    // The dependency plan depends on the original operation's exact inputs,
    // not only the referencers' bytes. Do not let a rebased operation publish
    // repairs computed from a different declaration/default or move preimage.
    use sha2::Digest;
    let mut preimages = action.changes().iter().collect::<Vec<_>>();
    preimages.sort_unstable_by_key(|(path, _)| path.to_string());
    for (path, change) in preimages {
        let old = match change {
            ApplyPatchFileChange::Update { .. } => Some(action.update_preimage(path)
                .ok_or("generated repair depends on an unavailable update preimage")?),
            ApplyPatchFileChange::Delete { content } => Some(content.as_str()),
            ApplyPatchFileChange::Add { .. } => action.destination_preimage(path),
        };
        let Some(old) = old else { continue };
        let digest = hex::encode(sha2::Sha256::digest(old.as_bytes()));
        if action.revision_guards().iter().any(|guard| {
            guard.expected_sha256.as_ref().is_some_and(|hash| hash.as_str() == digest)
                && action.cwd.join(&guard.path.to_string_lossy()).as_ref().ok() == Some(path)
        }) {
            continue;
        }
        let label = path.inferred_native_path_string().replace('\\', "/");
        if label.contains(['\r', '\n']) {
            return Err("invalid operation preimage guard");
        }
        writeln!(guards, "{GUARD_FILE_MARKER}{label}\n{EXPECT_MARKER}{}{digest}", SourceHashRef::SCHEME)
            .map_err(|_| "cannot encode operation preimage guard")?;
    }
    let mut suffix = String::new();
    let bind_endpoints = action.revision_guards().iter().any(|guard| guard.endpoint.is_some());
    let endpoints = authorize_edit_endpoints(
        action, ctx, environment, checkout, edits.iter().map(|edit| edit.path.as_str()),
    ).await?;
    for (edit, target_uri) in edits.into_iter().zip(endpoints) {
        if edit.source_sha256.len() != 64
            || !edit
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            || edit.changes.is_empty()
        {
            return Err("invalid repair endpoint or source guard");
        }
        let target = target_uri.to_abs_path().map_err(|_| INVALID_REPAIR_ENDPOINT)?;
        // Native patch textual paths are absolute and use forward slashes on
        // Windows; JSON serialization keeps literal data out of patch syntax.
        let label = target.as_path().to_str()
            .filter(|label| !label.contains(['\r', '\n']))
            .ok_or(INVALID_REPAIR_ENDPOINT)?;
        let label = if cfg!(windows) {
            label.replace('\\', "/")
        } else {
            label.into()
        };
        if bind_endpoints {
            writeln!(
                guards,
                "{GUARD_FILE_MARKER}{label}\n{EXPECT_MARKER}{}{}{GUARD_ENDPOINT_FIELD}{}",
                SourceHashRef::SCHEME, edit.source_sha256, target_uri.as_str(),
            ).map_err(|_| REPAIR_ENCODING_FAILED)?;
        }
        writeln!(suffix, "{UPDATE_FILE_MARKER}{label}").map_err(|_| REPAIR_ENCODING_FAILED)?;
        for change in edit.changes {
            if change.from.is_empty() || change.from == change.to || change.count != 1 {
                return Err("invalid literal replacement");
            }
            let old =
                serde_json::to_string(&change.from).map_err(|_| REPAIR_ENCODING_FAILED)?;
            let new =
                serde_json::to_string(&change.to).map_err(|_| REPAIR_ENCODING_FAILED)?;
            writeln!(
                suffix,
                "{CHANGE_CONTEXT_MARKER}{COUNTED_REPLACE_FORM} 1 {}{}\n-{old}\n+{new}",
                SourceHashRef::SCHEME,
                edit.source_sha256
            )
            .map_err(|_| REPAIR_ENCODING_FAILED)?;
        }
    }

    let body = action
        .patch
        .trim_end()
        .strip_suffix(END_PATCH_MARKER)
        .and_then(|body| body.strip_suffix('\n'))
        .ok_or("patch cannot be extended")?;
    // Native revision guards belong after the submitted header and any user
    // guards, but before the first file hunk.
    let mut hunk_start = 0;
    for line in body.split_inclusive('\n') {
        if [ADD_FILE_MARKER, DELETE_FILE_MARKER, UPDATE_FILE_MARKER]
            .iter()
            .any(|marker| line.trim_start().starts_with(marker))
        {
            break;
        }
        hunk_start += line.len();
    }
    if hunk_start == body.len() {
        return Err("patch has no file hunks for generated guards");
    }
    let (header, hunks) = body.split_at(hunk_start);
    let combined = format!("{header}{guards}{hunks}\n{suffix}{END_PATCH_MARKER}");
    let args =
        codex_apply_patch::parse_patch(&combined).map_err(|_| REPAIR_ENCODING_FAILED)?;
    let verified =
        codex_apply_patch::verify_apply_patch_args(args, &action.cwd, fs.as_ref())
            .await;
    let Ok(candidate) = verified else {
        return Err("repair guards or native patch verification did not match");
    };
    if !action
        .changes()
        .iter()
        .all(|(path, change)| candidate.changes().get(path) == Some(change))
    {
        return Err("original patch changed during repair planning");
    }
    Ok(candidate)
}

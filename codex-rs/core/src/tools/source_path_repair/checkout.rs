//! Owns which single checkout a patch belongs to.

use std::path::Path;
use std::path::PathBuf;

use codex_apply_patch::Hunk;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use tokio_util::sync::CancellationToken;

use crate::tools::sandboxing::ToolCtx;
use super::FILE_LIMIT;
use super::NATIVE_DEADLINE;
use super::RECONCILIATION_CANCELLED;
use super::completion;

const INVALID_ENDPOINT: &str = "invalid patch endpoint";

pub(super) const OUTSIDE_CHECKOUT: &str = "an operation endpoint is outside the selected checkout";

const CHECKOUT_LOOKUP_FAILED: &str = "checkout lookup could not complete";

pub(super) fn check_endpoint_count(count: usize) -> Result<(), &'static str> {
    if count > FILE_LIMIT {
        return Err("submitted endpoint count exceeds the reconciliation budget");
    }
    Ok(())
}

pub(super) fn move_destination(hunk: &Hunk, cwd: &PathUri) -> Result<Option<PathUri>, &'static str> {
    let Hunk::UpdateFile { move_path: Some(destination), .. } = hunk else {
        return Ok(None);
    };
    cwd.join(destination.to_str().ok_or("non-Unicode move path")?)
        .map(Some)
        .map_err(|_| "invalid move destination")
}

#[derive(Clone)]
pub(in crate::tools) struct Checkout {
    pub(super) root: AbsolutePathBuf,
    pub(super) git: bool,
    override_workspace: bool,
}

impl Checkout {
    pub(in crate::tools) fn workspace_override(&self) -> Option<&AbsolutePathBuf> {
        self.override_workspace.then_some(&self.root)
    }

    pub(super) async fn validate_endpoints(&self, endpoints: Vec<PathUri>) -> Result<(), &'static str> {
        let checkout = self.clone();
        tokio::task::spawn_blocking(move || {
            let root = checkout.root.as_path();
            for endpoint in endpoints {
                let absolute = endpoint.to_abs_path().map_err(|_| INVALID_ENDPOINT)?;
                let parent = absolute.as_path().parent().ok_or(INVALID_ENDPOINT)?;
                if relative_path(root, &endpoint).is_none()
                    || git_checkout(parent)?.as_deref() != checkout.git.then_some(root)
                {
                    return Err(OUTSIDE_CHECKOUT);
                }
            }
            Ok(())
        }).await.map_err(|_| CHECKOUT_LOOKUP_FAILED)?
    }
}

/// Select a single owner before acquiring the workspace lease. The submission
/// cwd is still the base for relative paths, permission checks and retries.
pub(in crate::tools) async fn checkout_for_admission(
    hunks: &[Hunk],
    cwd: &PathUri,
    ctx: &ToolCtx,
    cancellation: &CancellationToken,
) -> Result<Option<Checkout>, &'static str> {
    let turn = &ctx.turn;
    if hunks.is_empty()
        || !completion::managed(turn)
        || !turn.file_system_sandbox_policy().has_full_disk_read_access()
        || matches!(
            turn.permission_profile(),
            codex_protocol::models::PermissionProfile::External { .. }
        )
    {
        return Ok(None);
    }
    check_endpoint_count(hunks.len())?;
    let mut endpoints = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        endpoints.push(hunk.resolve_path(cwd).map_err(|_| INVALID_ENDPOINT)?);
        endpoints.extend(move_destination(hunk, cwd)?);
    }
    let cwd = cwd.to_abs_path().map_err(|_| "local patch directory unavailable")?;
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(RECONCILIATION_CANCELLED),
        result = tokio::time::timeout(NATIVE_DEADLINE, tokio::task::spawn_blocking(move || {
            let cwd = cwd.as_path();
            let cwd_checkout = git_checkout(cwd)?;
            let cwd_root = cwd_checkout.as_deref().unwrap_or(cwd);
            let mut owner = None;
            for endpoint in endpoints {
                let absolute = endpoint.to_abs_path().map_err(|_| INVALID_ENDPOINT)?;
                let parent = absolute.as_path().parent().ok_or(INVALID_ENDPOINT)?;
                let root = match git_checkout(parent)? {
                    Some(root) => root,
                    None if cwd_checkout.is_none() && absolute.as_path().starts_with(cwd) => {
                        // Keep the existing bounded fallback for non-Git cwd.
                        cwd.to_path_buf()
                    }
                    None => return Err(OUTSIDE_CHECKOUT),
                };
                if relative_path(&root, &endpoint).is_none() {
                    return Err(OUTSIDE_CHECKOUT);
                }
                if owner.as_ref().is_some_and(|selected| selected != &root) {
                    return Err("operation endpoints span multiple checkouts");
                }
                owner = Some(root);
            }
            let root = owner.ok_or("patch has no mutation endpoints")?;
            let override_workspace = root != cwd_root;
            if override_workspace {
                let canonical = root.canonicalize().map_err(|_| "cannot resolve the owning checkout")?;
                if dunce::simplified(&canonical) != root.as_path() {
                    return Err("the owning checkout must be addressed by its canonical local path");
                }
            }
            let git = cwd_checkout.is_some() || override_workspace;
            let root = AbsolutePathBuf::from_absolute_path(root).map_err(|_| "invalid checkout path")?;
            Ok(Some(Checkout { root, git, override_workspace }))
        })) => result
            .map_err(|_| "checkout lookup timed out")?
            .map_err(|_| CHECKOUT_LOOKUP_FAILED)?,
    }
}

fn git_checkout(directory: &Path) -> Result<Option<PathBuf>, &'static str> {
    // Match the workspace gate's marker semantics and do not treat errors
    // as absence. Walking lexical parents also supports not-yet-created dirs.
    crate::git_workspace::nearest_git_marker(directory, |_| {})
        .map(|marker| marker.map(|(root, _)| root.to_path_buf()))
        .map_err(|_| "owning checkout marker could not be inspected")
}

pub(super) fn relative_path(root: &Path, path: &PathUri) -> Option<String> {
    let absolute = path.to_abs_path().ok()?;
    let path = absolute.as_path().strip_prefix(root).ok()?.to_str()?;
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into()
    };
    portable_relative(&path).then_some(path)
}

pub(super) fn portable_relative(path: &str) -> bool {
    path == path.trim()
        && !path.contains(['\\', ':', '\0', '\r', '\n'])
        && path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..") && !segment.eq_ignore_ascii_case(".git")
        })
}

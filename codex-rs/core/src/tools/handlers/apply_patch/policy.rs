use std::collections::BTreeSet;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::apply_granted_turn_permissions;
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_exec_server::ExecutorFileSystem;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

// A vendor directory, a caller's provenance claim, or a digest supplied in
// the patch is not evidence. Match the final bytes to a regular member of an
// independently pinned archive, and only for one create-only write. Updates,
// moves, test launches, and all other permissions retain their normal rules.
async fn preserves_pinned_upstream(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> bool {
    const COMMIT: &str = "3acc79c0c841844675bc53a605922dbfc441e750";
    const ARCHIVE_SHA256: &str = "f2893d0562f9445fb2510f84ead290919f80b978e38432d91615b70f5033bf41";
    const MAX_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;

    let Some((path, ApplyPatchFileChange::Add { content })) = action.changes().iter().next()
    else {
        return false;
    };
    if !action.is_single_creation(path, content) || content.len() > MAX_ARCHIVE_BYTES {
        return false;
    }
    let Some((archive, member)) = action.cwd.ancestors().find_map(|root| {
        let upstream = root.join("third_party/cargo").ok()?;
        if !path.starts_with(&upstream) {
            return None;
        }
        let mut components = Vec::new();
        for part in path.ancestors().take_while(|part| part != &upstream) {
            let name = part.basename()?;
            if name.is_empty() || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\', ':'])
            {
                return None;
            }
            components.push(name);
        }
        components.reverse();
        let member = format!("cargo-{COMMIT}/{}", components.join("/"));
        let archive = root.join(&format!(".scratch/cargo-{COMMIT}.tar.gz")).ok()?;
        Some((archive, member))
    }) else {
        return false;
    };
    let Ok(Some(bytes)) = fs.read_file_bounded(&archive, MAX_ARCHIVE_BYTES, Some(sandbox)).await
    else {
        return false;
    };
    let expected = content.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        if hex::encode(Sha256::digest(&bytes)) != ARCHIVE_SHA256 {
            return false;
        }
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
        let Ok(entries) = archive.entries() else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            if entry.path_bytes().as_ref() != member.as_bytes() {
                continue;
            }
            if !entry.header().entry_type().is_file() || entry.size() != expected.len() as u64 {
                return false;
            }
            let mut source = Vec::new();
            return entry
                .take(expected.len() as u64)
                .read_to_end(&mut source)
                .is_ok()
                && source == expected;
        }
        false
    }).await.unwrap_or(false)
}

pub(in crate::tools::handlers) async fn refuse_test_creation(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> Result<(), FunctionCallError> {
    use codex_shell_command::validation::ValidationPolicyClassification;
    use codex_shell_command::validation::source_declares_test;

    let creates_test = action.changes().iter().any(|(path, change)| match change {
        ApplyPatchFileChange::Add { content } => source_declares_test(&path.to_string(), content),
        ApplyPatchFileChange::Update { unified_diff, move_path, new_content } => {
            let name = move_path.as_ref().unwrap_or(path).to_string();
            if move_path.is_some()
                && !source_declares_test(&path.to_string(), new_content)
                && source_declares_test(&name, new_content)
            {
                return true;
            }
            let mut removed = Vec::new();
            let mut added = Vec::new();
            for line in unified_diff.lines() {
                if line.starts_with("+++") || line.starts_with("---") {
                    continue;
                }
                if let Some(line) = line.strip_prefix('-')
                    && source_declares_test(&name, line)
                {
                    removed.push(line.trim());
                } else if let Some(line) = line.strip_prefix('+')
                    && source_declares_test(&name, line)
                {
                    added.push(line.trim());
                }
            }
            added.into_iter().any(|line| {
                if let Some(index) = removed.iter().position(|prior| *prior == line) {
                    removed.swap_remove(index);
                    false
                } else {
                    true
                }
            })
        }
        ApplyPatchFileChange::Delete { .. } => false,
    });
    if creates_test && !preserves_pinned_upstream(action, fs, sandbox).await {
        return Err(FunctionCallError::RespondToModel(
            ValidationPolicyClassification::TEST_CREATION_REFUSAL.into(),
        ));
    }
    Ok(())
}

pub(in crate::tools::handlers) fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    let mut keys = Vec::new();
    for (path, change) in action.changes() {
        keys.push(path.clone());

        if let ApplyPatchFileChange::Update { move_path, .. } = change
            && let Some(dest) = move_path
        {
            keys.push(dest.clone());
        }
    }

    keys
}

fn write_permissions_for_paths(
    file_paths: &[AbsolutePathBuf],
    file_system_sandbox_policy: &codex_protocol::permissions::FileSystemSandboxPolicy,
    cwd: &AbsolutePathBuf,
) -> Option<AdditionalPermissionProfile> {
    let write_access = file_system_sandbox_policy.prepare_access_with_cwd(cwd.as_path());
    let write_paths = file_paths
        .iter()
        .map(|path| {
            path.parent()
                .unwrap_or_else(|| path.clone())
                .into_path_buf()
        })
        .filter(|path| !write_access.can_write_path(path.as_path()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(AbsolutePathBuf::from_absolute_path)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;

    let permissions = (!write_paths.is_empty()).then_some(AdditionalPermissionProfile {
        file_system: Some(FileSystemPermissions::from_read_write_roots(
            Some(vec![]),
            Some(write_paths),
        )),
        ..Default::default()
    })?;

    normalize_additional_permissions(permissions).ok()
}

pub(in crate::tools::handlers) async fn effective_patch_permissions(
    session: &Session,
    turn: &TurnContext,
    approval_scope_id: &str,
    action: &ApplyPatchAction,
    cwd: &PathUri,
) -> std::io::Result<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    let file_paths = file_paths_for_action(action);
    let native_cwd = match cwd.to_abs_path() {
        Ok(native_cwd) => native_cwd,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let granted_permissions = merge_uri_permission_profiles(
        session
            .granted_session_permissions(approval_scope_id)
            .await
            .as_ref(),
        session
            .granted_turn_permissions(approval_scope_id)
            .await
            .as_ref(),
    );
    let granted_permissions = granted_permissions
        .map(AdditionalPermissionProfile::try_from)
        .transpose()?;
    let base_file_system_sandbox_policy = turn.file_system_sandbox_policy();
    let file_system_sandbox_policy = effective_file_system_sandbox_policy(
        &base_file_system_sandbox_policy,
        granted_permissions.as_ref(),
    );
    let native_file_paths = match file_paths
        .iter()
        .map(PathUri::to_abs_path)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(native_file_paths) => native_file_paths,
        Err(error) => {
            return external_patch_permissions(turn, file_paths).ok_or(error);
        }
    };
    let effective_additional_permissions = apply_granted_turn_permissions(
        session,
        approval_scope_id,
        native_cwd.as_path(),
        crate::sandboxing::SandboxPermissions::UseDefault,
        write_permissions_for_paths(&native_file_paths, &file_system_sandbox_policy, &native_cwd),
    )
    .await;

    Ok((
        file_paths,
        effective_additional_permissions,
        file_system_sandbox_policy,
    ))
}

fn external_patch_permissions(
    turn: &TurnContext,
    file_paths: Vec<PathUri>,
) -> Option<(
    Vec<PathUri>,
    crate::tools::handlers::EffectiveAdditionalPermissions,
    codex_protocol::permissions::FileSystemSandboxPolicy,
)> {
    matches!(
        turn.permission_profile(),
        PermissionProfile::External { .. }
    )
    .then(|| {
        (
            file_paths,
            crate::tools::handlers::EffectiveAdditionalPermissions {
                sandbox_permissions: crate::sandboxing::SandboxPermissions::UseDefault,
                additional_permissions_uri: None,
                permissions_preapproved: false,
            },
            codex_protocol::permissions::FileSystemSandboxPolicy::external_sandbox(),
        )
    })
}

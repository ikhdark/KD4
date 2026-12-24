use std::collections::BTreeSet;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::apply_granted_turn_permissions;
use codex_apply_patch::ApplyPatchAction;
use codex_exec_server::ExecutorFileSystem;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_sandboxing::policy_transforms::effective_file_system_sandbox_policy;
use codex_sandboxing::policy_transforms::merge_uri_permission_profiles;
use codex_sandboxing::policy_transforms::normalize_additional_permissions;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;

mod upstream {
    //! Only immutable build inputs supply pins. Never trust a caller's digest,
    //! the patch, or a lockfile from the mutable target checkout.
    use codex_apply_patch::{ApplyPatchAction, ApplyPatchFileChange};
    use codex_exec_server::ExecutorFileSystem;
    use codex_utils_path_uri::PathUri;
    use serde::Deserialize;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::sync::LazyLock;

    const MAX_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;

    struct Pin {
        destination: String,
        member_root: String,
        archive: String,
        sha256: String,
    }

    fn bootstrap_pin() -> Option<Pin> {
        // Use the same immutable upstream identity as the shipped build owner.
        let script = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/build/build-vendored-cargo.ps1"));
        let value = |prefix: &str| script.lines().find_map(|line| line.strip_prefix(prefix))?.strip_suffix('\'');
        let commit = value("$commit = '")?;
        let digest = value("$archiveDigest = '")?;
        let project = script.lines().find_map(|line| line.strip_prefix("$archiveName = \""))?
            .strip_suffix("-$commit.tar.gz\"")?;
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        Some(Pin {
            destination: project.into(),
            member_root: format!("{project}-{commit}"),
            archive: format!("{project}-{commit}.tar.gz"),
            sha256: digest.into(),
        })
    }

    static PINS: LazyLock<Vec<Pin>> = LazyLock::new(|| {
        #[derive(Deserialize)]
        struct Lock { package: Vec<Package> }
        #[derive(Deserialize)]
        struct Package {
            name: String,
            version: String,
            source: Option<String>,
            checksum: Option<String>,
        }

        let mut pins: Vec<_> = bootstrap_pin().into_iter().collect();
        // Official registry packages have an independently pinned archive hash
        // and a versioned member prefix. Git/path dependencies do not.
        if let Ok(lock) = toml::from_str::<Lock>(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"))) {
            for package in lock.package {
                if package.source.as_deref() != Some("registry+https://github.com/rust-lang/crates.io-index") { continue; }
                let Some(sha256) = package.checksum else { continue; };
                let stem = format!("{}-{}", package.name, package.version);
                pins.push(Pin {
                    destination: stem.clone(),
                    archive: format!("{stem}.crate"),
                    member_root: stem,
                    sha256,
                });
            }
        }
        pins
    });

    fn resolve(root: &PathUri, path: &PathUri) -> Option<(PathUri, String, &'static Pin)> {
        let vendor = root.join("third_party").ok()?;
        if !path.starts_with(&vendor) { return None; }
        let mut components = Vec::new();
        for part in path.ancestors().take_while(|part| part != &vendor) {
            let name = part.basename()?;
            if name.is_empty() || name.ends_with(['.', ' ']) || name.contains(['/', '\\', ':']) { return None; }
            components.push(name);
        }
        let destination = components.pop()?;
        if components.is_empty() { return None; }
        let pin = PINS.iter().find(|pin| pin.destination == destination)?;
        components.reverse();
        let member = format!("{}/{}", pin.member_root, components.join("/"));
        let archive = root.join(&format!(".scratch/{}", pin.archive)).ok()?;
        Some((archive, member, pin))
    }

    pub(super) async fn preserves_pinned_upstream(
        action: &ApplyPatchAction,
        fs: &dyn ExecutorFileSystem,
        sandbox: &codex_file_system::FileSystemSandboxContext,
    ) -> bool {
        let Some((path, ApplyPatchFileChange::Add { content })) = action.changes().iter().next() else {
            return false;
        };
        if !action.is_single_creation(path, content) || content.len() > MAX_ARCHIVE_BYTES { return false; }
        if !action.mutation_endpoints().all(|(requested, actual)| requested == actual) { return false; }
        let Some((archive, member, pin)) = action.cwd.ancestors().find_map(|root| resolve(&root, path))
            else { return false; };
        let Ok(Some(bytes)) = fs.read_file_bounded(&archive, MAX_ARCHIVE_BYTES, Some(sandbox)).await
            else { return false; };
        let expected = content.as_bytes().to_vec();
        tokio::task::spawn_blocking(move || {
            if hex::encode(Sha256::digest(&bytes)) != pin.sha256 { return false; }
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(bytes.as_slice()));
            let Ok(entries) = archive.entries() else { return false; };
            let mut found = false;
            for entry in entries {
                let Ok(entry) = entry else { return false; };
                if entry.path_bytes().as_ref() != member.as_bytes() { continue; }
                if found || !entry.header().entry_type().is_file() || entry.size() != expected.len() as u64 {
                    return false;
                }
                let mut source = Vec::new();
                if entry.take(expected.len() as u64).read_to_end(&mut source).is_err() || source != expected {
                    return false;
                }
                found = true;
            }
            found
        }).await.unwrap_or(false)
    }
}
use upstream::preserves_pinned_upstream;

pub(crate) fn publication_refusal(
    source: &PathUri, before: Option<&str>, destination: &PathUri, after: &str,
) -> Option<&'static str> {
    use codex_shell_command::validation::{source_authors_test, source_declares_test, ValidationPolicyClassification};
    let authored = match before {
        None => source_declares_test(destination.as_str(), after),
        Some(before) => source_authors_test(source.as_str(), before, destination.as_str(), after),
    };
    authored.then_some(ValidationPolicyClassification::TEST_CREATION_REFUSAL)
}

pub(in crate::tools::handlers) async fn refuse_test_creation(
    action: &ApplyPatchAction,
    fs: &dyn ExecutorFileSystem,
    sandbox: &codex_file_system::FileSystemSandboxContext,
) -> Result<(), FunctionCallError> {
    if let Err(reason) = action.check_publications(publication_refusal)
        && !preserves_pinned_upstream(action, fs, sandbox).await
    {
        return Err(FunctionCallError::RespondToModel(reason.into()));
    }
    Ok(())
}

pub(in crate::tools::handlers) fn file_paths_for_action(action: &ApplyPatchAction) -> Vec<PathUri> {
    action.mutation_endpoints().flat_map(|(path, endpoint)| {
        std::iter::once(path.clone()).chain((path != endpoint).then(|| endpoint.clone()))
    }).collect()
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

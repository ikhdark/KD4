//! Reconcile operation-local dependencies using guarded native patches.
//!
//! The native patch owner runs this automatically before publishing its result. Explicit moves and unique,
//! nonempty byte-identical add/delete pairs prove file transitions. A directory
//! redirect requires a checkout inventory proving the corresponding complete
//! subtree transition. Only unambiguous checkout-local text references are
//! edited in the mutation endpoints' owning checkout, using existing patch
//! authority and exact source guards. Historical
//! records, build outputs, and vendored inputs are excluded; unrelated defects
//! are reported separately, not repaired here.
//!
//! Shell commands remain under ordinary execution admission. Direct shell
//! writes are outside the native patch boundary; a shell mutation warning is
//! not reconciliation evidence.
mod inventory;
pub(crate) mod completion;
mod rust_interfaces;
mod transitions;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::session::turn_context::TurnEnvironment;
use crate::tools::hook_names::HookToolName;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;

const FILE_LIMIT: usize = 64;
const REPLACEMENT_LIMIT: usize = 256;
const END_PATCH: &str = "*** End Patch";
const INVALID_ENDPOINT: &str = "invalid patch endpoint";
const OUTSIDE_CHECKOUT: &str = "an operation endpoint is outside the selected checkout";
const CHECKOUT_LOOKUP_FAILED: &str = "checkout lookup could not complete";
const RECONCILIATION_CANCELLED: &str = "turn cancelled before reconciliation";

fn check_endpoint_count(count: usize) -> Result<(), &'static str> {
    if count > FILE_LIMIT {
        return Err("submitted endpoint count exceeds the reconciliation budget");
    }
    Ok(())
}

fn move_destination(hunk: &Hunk, cwd: &PathUri) -> Result<Option<PathUri>, &'static str> {
    let Hunk::UpdateFile { move_path: Some(destination), .. } = hunk else {
        return Ok(None);
    };
    cwd.join(destination.to_str().ok_or("non-Unicode move path")?)
        .map(Some)
        .map_err(|_| "invalid move destination")
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    source_sha256: String,
    changes: Vec<Replacement>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    from: String,
    to: String,
    count: usize,
}

/// Preserve the first loss of coverage independently of bounded display
/// samples. This is not an assertion that any particular consumer is broken.
#[derive(Clone, Deserialize, serde::Serialize)]
pub(super) struct CoverageGap(String);

impl CoverageGap {
    fn new(reason: &str) -> Self {
        Self(reason[..reason.floor_char_boundary(256)].to_owned())
    }
}

pub(super) struct Reconciliation {
    gap: Option<CoverageGap>,
    completion: Option<completion::Preparation>,
    scan: Option<(PathBuf, inventory::Scan)>,
    diagnostics: Vec<String>,
    active: bool,
    reference_inventory: bool,
    unrelated: Vec<String>,
}

impl Reconciliation {
    pub(super) async fn register(
        &mut self, action: &ApplyPatchAction, ctx: &ToolCtx,
    ) -> Option<completion::Admission> {
        let prepared = self.completion.is_some();
        match completion::register(
            ctx.session.as_ref(), ctx.turn.as_ref(), action, self.completion.take(), self.gap.clone(),
        ).await {
            Ok(admission) => admission,
            Err(error) => {
                tracing::debug!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch detail not registered");
                let reason = if prepared {
                    "managed-patch detail was not registered"
                } else {
                    self.diagnostics.last().map(String::as_str)
                        .unwrap_or("no single checkout could be established for reconciliation")
                };
                let gap = self.gap.get_or_insert_with(|| CoverageGap::new(reason));
                // A coverage record is not a mutation receipt. Keep it even
                // if admission fails before we have an authenticated intent.
                if let Err(error) = completion::record_gap(ctx, None, gap.clone()).await {
                    tracing::warn!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch coverage could not be persisted");
                    self.diagnostics.push("managed-patch coverage could not be persisted".into());
                }
                None
            }
        }
    }

    pub(super) fn native_diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Called by the mutation owner, before publication of the tool's terminal
    /// outcome. A failed/partial patch cannot certify the desired post-state.
    pub(super) async fn finish(
        &mut self,
        ctx: &ToolCtx,
        admission: Option<completion::Admission>,
        applied: bool,
        delta: &codex_apply_patch::AppliedPatchDelta,
    ) -> Option<String> {
        let managed = admission.is_some();
        let id = admission.as_ref().map(completion::Admission::id);
        let known_gap = self.gap.is_some();
        if let Some(admission) = admission {
            match admission.finish(ctx.session.as_ref(), delta, applied, &self.diagnostics).await {
                Ok((diagnostics, gap)) => {
                    self.gap = self.gap.take().or(gap);
                    self.diagnostics.extend(diagnostics);
                }
                Err(error) => {
                    tracing::warn!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch evidence could not be settled");
                    self.gap.get_or_insert_with(|| CoverageGap::new("managed-patch evidence could not be settled durably"));
                    self.diagnostics.push("managed-patch evidence could not be settled durably".into());
                }
            }
        }
        let may_have_mutated = !delta.has_no_effects();
        if may_have_mutated && !applied {
            self.diagnostics
                .push("partial or failed commit; projected dependencies are not certified".into());
        } else if may_have_mutated && let Some((root, scan)) = self.scan.take() {
            let verified = tokio::time::timeout(NATIVE_DEADLINE, async move {
                let permit = RECONCILIATION_SLOTS.acquire().await.ok()?;
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    scan.verify(&root)
                })
                .await
                .ok()
            })
            .await;
            match verified {
                Ok(Some(diagnostics)) => {
                    if let Some(issue) = diagnostics.first() {
                        self.gap.get_or_insert_with(|| CoverageGap::new(issue));
                    }
                    self.diagnostics.extend(diagnostics);
                }
                _ => {
                    let reason = "post-commit verification did not complete";
                    self.gap.get_or_insert_with(|| CoverageGap::new(reason));
                    self.diagnostics.push(reason.into());
                }
            }
        }
        if !may_have_mutated {
            self.gap = None;
        } else if !known_gap && id.is_some() && let Some(gap) = &self.gap
            && let Err(error) = completion::record_gap(ctx, id, gap.clone()).await
        {
            tracing::warn!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch readback gap could not be persisted");
            self.diagnostics.push("managed-patch coverage could not be persisted".into());
        }
        if !(managed || self.active || self.gap.is_some()) || (!may_have_mutated && self.diagnostics.is_empty()) {
            return None;
        }
        // Full integrity is only asserted for the declared static scope.
        let mut note = if let Some(gap) = &self.gap {
            let mut note = format!(
                "Dependency reconciliation incomplete: {}. External and dynamic consumers are not certified.", gap.0,
            );
            for diagnostic in &self.diagnostics {
                if diagnostic != &gap.0 {
                    note.push_str("\n- ");
                    note.push_str(diagnostic);
                }
            }
            note
        } else if !self.diagnostics.is_empty() {
            format!(
                "Dependency reconciliation: readback diagnostics (coverage limited to checkout-local static references; external and dynamic consumers are not certified):\n- {}",
                self.diagnostics.join("\n- "),
            )
        } else if self.reference_inventory {
            "Dependency reconciliation: verified within the supported checkout-local static reference scope; external and dynamic consumers are not certified.".into()
        } else {
            "Dependency reconciliation: verified exact postimages; no supported reference transition detected. Semantic consumers are not certified.".into()
        };
        if !self.unrelated.is_empty() {
            note.push_str("\nPre-existing unrelated dependencies (not changed):\n- ");
            note.push_str(&self.unrelated.join("\n- "));
        }
        Some(note)
    }

    pub(super) fn coverage_notice(&self) -> Option<serde_json::Value> {
        self.gap.as_ref().map(|gap| serde_json::json!({
            "kind": "dependency_coverage_incomplete",
            "reason": gap,
        }))
    }
}

const NATIVE_DEADLINE: Duration = Duration::from_secs(8);
static RECONCILIATION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(super) async fn prepare(
    action: ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    cancellation: &CancellationToken,
    checkout: Option<Checkout>,
    untracked: bool,
) -> (ApplyPatchAction, Reconciliation) {
    let mut state = Reconciliation {
        gap: None,
        completion: None,
        scan: None,
        diagnostics: Vec::new(),
        active: false,
        reference_inventory: false,
        unrelated: Vec::new(),
    };
    let managed = completion::managed(ctx.turn.as_ref());
    let changes_existing = action.changes().iter().any(|(path, change)| match change {
        ApplyPatchFileChange::Add { .. } => action.destination_preimage(path).is_some(),
        ApplyPatchFileChange::Delete { .. } | ApplyPatchFileChange::Update { .. } => true,
    });
    if action.is_empty() || (!changes_existing && !managed) {
        return (action, state);
    }
    state.active = true;
    let Some(checkout) = checkout else {
        if untracked {
            // No single checkout owns this patch: it is an ordinary patch.
            state.active = false;
        } else {
            state.diagnostics.push(
                "checkout reconciliation requires a local environment with unrestricted reads".into(),
            );
        }
        return (action, state);
    };
    let root = checkout.root.as_path();
    let analyzed = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(RECONCILIATION_CANCELLED),
        analysis = tokio::time::timeout(NATIVE_DEADLINE, async {
            // Check again under the admitted lease in case an endpoint's
            // ownership changed while we waited for the workspace.
            let endpoints = action.changes().iter().flat_map(|(path, change)| {
                let destination = match change {
                    ApplyPatchFileChange::Update { move_path, .. } => move_path.as_ref(),
                    _ => None,
                };
                std::iter::once(path.clone()).chain(destination.cloned())
            }).collect();
            checkout.validate_endpoints(endpoints).await?;
            transitions::derive(root, &action, managed)
        }) => analysis.unwrap_or(Err("checkout or operation analysis timed out")),
    };
    let mut impact = match analyzed {
        Ok(value) => value,
        Err(reason) => {
            state.diagnostics.push(reason.into());
            return (action, state);
        }
    };
    if impact.projected.is_empty() && !managed {
        state.active = false;
        return (action, state);
    }
    state.diagnostics.append(&mut impact.diagnostics);

    state.reference_inventory = !impact.transitions.is_empty();

    // Preserve the existing narrowly recognized AST-backed path rewrites, but
    // audit their projected output with the native scope, not a sampled prefix.
    let only_additions = action
        .changes()
        .values()
        .all(|change| matches!(change, ApplyPatchFileChange::Add { .. }));
    let generated_writes = !has_patch_pre_hook(ctx);
    for (path, change) in action.changes() {
        if let ApplyPatchFileChange::Update {
            new_content,
            move_path: None,
            ..
        } = change
            && let Some(path) = relative_path(root, path)
            && !impact.projected.contains_key(&path)
        {
            impact.projected.insert(path, Some(new_content.to_string()));
        }
    }

    let scan_root = root.to_path_buf();
    let transitions = impact.transitions.clone();
    let scanned = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("turn cancelled before reference inventory completed"),
        scan = tokio::time::timeout(NATIVE_DEADLINE, async {
            let permit = RECONCILIATION_SLOTS.acquire().await
                .map_err(|_| "reconciliation worker unavailable")?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                inventory::scan(&scan_root, &transitions, &impact.projected, &[], &impact.scope)
            }).await.map_err(|_| "reference inventory worker failed")
        }) => scan.unwrap_or(Err("reference inventory timed out")),
    };
    let mut scan = match scanned {
        Ok(scan) => scan,
        Err(reason) => {
            state.diagnostics.push(reason.into());
            return (action, state);
        }
    };
    if managed {
        state.gap = scan.gap.clone().or(impact.gap);
        match completion::prepare(
            root.to_path_buf(), impact.transitions, std::mem::take(&mut scan.proven_directories),
            impact.rust_consumers, scan.scope.clone(),
        ).await {
            Ok(preparation) => state.completion = Some(preparation),
            Err(reason) => {
                state.gap.get_or_insert_with(|| CoverageGap::new(reason));
                state.diagnostics.push(reason.into());
            }
        }
    }
    let mut candidate = None;
    if !scan.edits.is_empty() {
        let result = if !generated_writes {
            Err("a pre-tool hook governs the submitted patch; generated mutations were not admitted")
        } else if impact.omitted_names {
            Err("the reference inventory exceeded its bound; no generated edits were admitted")
        } else if only_additions {
            Err(
                "operation holds an additions-only workspace lease; generated writes were not authorized",
            )
        } else {
            let mut excluded = action
                .changes()
                .keys()
                .filter_map(|path| relative_path(root, path))
                .collect::<BTreeSet<_>>();
            excluded.extend(action.revision_guards().iter().filter_map(|guard| {
                let endpoint = action.cwd.join(guard.path.to_str()?).ok()?;
                relative_path(root, &endpoint)
            }));
            let edits = scan.edits.clone();
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err("turn cancelled before generated guards could be admitted"),
                result = tokio::time::timeout(NATIVE_DEADLINE, append_edits(&action, ctx, environment, &checkout, excluded, edits)) => {
                    result.unwrap_or(Err("generated guards could not be admitted within the deadline"))
                }
            }
        };
        match result {
            Ok(combined) => candidate = Some(combined),
            Err(reason) => {
                scan.discard_edits();
                state.diagnostics.push(reason.into());
            }
        }
    }
    state.diagnostics.append(&mut scan.diagnostics);
    state.unrelated.append(&mut scan.unrelated);
    state.scan = Some((root.to_path_buf(), scan));
    (candidate.unwrap_or(action), state)
}

fn has_patch_pre_hook(ctx: &ToolCtx) -> bool {
    let hooks = ctx.session.hooks();
    let handler = match ctx.tool_name.to_string().as_str() {
        "exec_command" => HookToolName::exec_command(),
        "apply_patch" => HookToolName::apply_patch(),
        _ => HookToolName::bash(),
    };
    [handler, HookToolName::apply_patch()]
        .iter()
        .any(|name| hooks.has_pre_tool_use_handler_for(name.name(), name.matcher_aliases()))
}

#[derive(Clone)]
pub(super) struct Checkout {
    root: AbsolutePathBuf,
    git: bool,
    override_workspace: bool,
}

impl Checkout {
    pub(super) fn workspace_override(&self) -> Option<&AbsolutePathBuf> {
        self.override_workspace.then_some(&self.root)
    }

    async fn validate_endpoints(&self, endpoints: Vec<PathUri>) -> Result<(), &'static str> {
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
pub(super) async fn checkout_for_admission(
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

const INVALID_REPAIR_ENDPOINT: &str = "invalid repair endpoint";
const REPAIR_ENCODING_FAILED: &str = "cannot encode repair patch";

async fn append_edits(
    action: &ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    checkout: &Checkout,
    excluded: BTreeSet<String>,
    edits: Vec<Edit>,
) -> Result<ApplyPatchAction, &'static str> {
    let root = checkout.root.as_path();
    let turn = &ctx.turn;
    let policy = turn.file_system_sandbox_policy();
    let sandbox = codex_file_system::FileSystemSandboxContext::default();
    let permission_cwd = environment.native_cwd();
    let write_access = policy.prepare_access_with_cwd(permission_cwd.as_path());
    let fs = environment.environment.get_filesystem();
    let case = inventory::CaseKeys::new(root);
    let mut seen = excluded
        .iter()
        .map(|path| case.path(path))
        .collect::<BTreeSet<_>>();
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
        writeln!(guards, "*** Guard File: {label}\n*** Expect: sha256:{digest}")
            .map_err(|_| "cannot encode operation preimage guard")?;
    }
    let mut suffix = String::new();
    let bind_endpoints = action.revision_guards().iter().any(|guard| guard.endpoint.is_some());
    let mut endpoints = Vec::with_capacity(edits.len());
    for edit in edits {
        if !portable_relative(&edit.path)
            || inventory::is_historical(&edit.path)
            || !seen.insert(case.path(&edit.path))
            || edit.source_sha256.len() != 64
            || !edit
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
            || edit.changes.is_empty()
        {
            return Err("invalid repair endpoint or source guard");
        }
        let target =
            codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root.join(&edit.path))
                .map_err(|_| INVALID_REPAIR_ENDPOINT)?;
        let target_uri = PathUri::from_abs_path(&target);
        if !write_access.can_write_path(target.as_path())
            || target
                .parent()
                .is_none_or(|parent| !write_access.can_write_path(parent.as_path()))
            || fs
                .canonicalize(&target_uri, Some(&sandbox))
                .await
                .ok()
                .as_ref()
                != Some(&target_uri)
        {
            return Err("a repair endpoint lacks write authority or resolves elsewhere");
        }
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
                "*** Guard File: {label}\n*** Expect: sha256:{} endpoint:{}",
                edit.source_sha256, target_uri.as_str(),
            ).map_err(|_| REPAIR_ENCODING_FAILED)?;
        }
        endpoints.push(target_uri);
        writeln!(suffix, "*** Update File: {label}").map_err(|_| REPAIR_ENCODING_FAILED)?;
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
                "@@ codex-replace 1 sha256:{}\n-{old}\n+{new}",
                edit.source_sha256
            )
            .map_err(|_| REPAIR_ENCODING_FAILED)?;
        }
    }
    checkout.validate_endpoints(endpoints.clone()).await?;
    if !ApplyPatchRuntime::automatic_updates_authorized(ctx, endpoints).await {
        return Err("repair endpoints are outside the active assignment");
    }

    let body = action
        .patch
        .trim_end()
        .strip_suffix("\n*** End Patch")
        .ok_or("patch cannot be extended")?;
    // Native revision guards belong after the submitted header and any user
    // guards, but before the first file hunk.
    let mut hunk_start = 0;
    for line in body.split_inclusive('\n') {
        if ["*** Add File: ", "*** Delete File: ", "*** Update File: "]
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
    let combined = format!("{header}{guards}{hunks}\n{suffix}{END_PATCH}");
    let args =
        codex_apply_patch::parse_patch(&combined).map_err(|_| REPAIR_ENCODING_FAILED)?;
    let verified =
        codex_apply_patch::verify_apply_patch_args(args, &action.cwd, fs.as_ref(), Some(&sandbox))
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

fn relative_path(root: &Path, path: &PathUri) -> Option<String> {
    let absolute = path.to_abs_path().ok()?;
    let path = absolute.as_path().strip_prefix(root).ok()?.to_str()?;
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into()
    };
    portable_relative(&path).then_some(path)
}

fn portable_relative(path: &str) -> bool {
    path == path.trim()
        && !path.contains(['\\', ':', '\0', '\r', '\n'])
        && path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..") && !segment.eq_ignore_ascii_case(".git")
        })
}

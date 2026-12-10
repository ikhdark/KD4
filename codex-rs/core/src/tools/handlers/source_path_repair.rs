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
//! Opaque shell commands remain under ordinary execution admission (including
//! Cargo). Direct shell writes are outside the native patch boundary, and a
//! shell mutation warning is not reconciliation evidence.
//!
//! KDR owns the isolated, receipt-bound Windows CLI/Code Mode comparisons in
//! `scripts/harness/tools/dependency_reconciliation_benchmark.rs`. Compare
//! state and diagnostics before elapsed time. Its `enforcement-rollback`
//! workload preserves ordinary read-only execution, Cargo, and patch
//! reconciliation while expecting opaque commands to stay outside the gate.
//! Qualifying a narrower shell boundary is separate: it must prevent
//! unmediated source publication without breaking those ordinary workflows.
//! Passing rollback alone does not qualify such a boundary.
mod inventory;
pub(crate) mod completion;
mod rust_cargo_proof;
mod rust_interfaces;
mod transitions;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_apply_patch::Hunk;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::session::turn_context::TurnEnvironment;
use crate::tools::hook_names::HookToolName;
use crate::tools::runtimes::apply_patch::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;

const DEADLINE: Duration = Duration::from_secs(3);
const INPUT_LIMIT: usize = 64 * 1024;
const OUTPUT_LIMIT: usize = 256 * 1024;
const FILE_LIMIT: usize = 64;
const REPLACEMENT_LIMIT: usize = 256;
const END_PATCH: &str = "*** End Patch";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairPlan {
    version: u32,
    edits: Vec<Edit>,
    #[serde(default)]
    skipped: Option<String>,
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

pub(super) struct Reconciliation {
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
    ) -> std::io::Result<Option<completion::Admission>> {
        if completion::managed(ctx.turn.as_ref()) && !action.is_empty()
            && self.completion.is_none() && !self.diagnostics.is_empty()
        {
            return Err(std::io::Error::other(self.diagnostics.join("; ")));
        }
        completion::register(ctx.session.as_ref(), ctx.turn.as_ref(), action, self.completion.take()).await
    }

    pub(super) fn native_diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Called by the mutation owner, before publication of the tool's terminal
    /// outcome. A failed/partial patch cannot certify the desired post-state.
    pub(super) async fn finish(
        mut self,
        ctx: &ToolCtx,
        admission: Option<completion::Admission>,
        applied: bool,
        delta: &codex_apply_patch::AppliedPatchDelta,
    ) -> Option<String> {
        let managed = admission.is_some();
        if let Some(admission) = admission {
            match admission.finish(ctx.session.as_ref(), delta, applied, &self.diagnostics).await {
                Ok(diagnostics) => self.diagnostics.extend(diagnostics),
                Err(error) => {
                    tracing::warn!(%error, "managed-patch evidence could not be settled");
                    self.diagnostics.push("managed-patch evidence could not be settled durably".into());
                }
            }
        }
        let may_have_mutated = !delta.is_exact() || !delta.is_empty();
        if may_have_mutated && !applied {
            self.diagnostics
                .push("partial or failed commit; projected dependencies are not certified".into());
        } else if may_have_mutated && let Some((root, scan)) = self.scan {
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
                Ok(Some(diagnostics)) => self.diagnostics.extend(diagnostics),
                _ => self
                    .diagnostics
                    .push("post-commit verification did not complete".into()),
            }
        }
        if !(managed || self.active) || (!may_have_mutated && self.diagnostics.is_empty()) {
            return None;
        }
        // Full integrity is only asserted for the declared static scope.
        let mut note = if !self.diagnostics.is_empty() {
            format!(
                "Dependency reconciliation: affected state accounted for with diagnostics (coverage limited to checkout-local static references; external and dynamic consumers are not certified):\n- {}",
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
}

const NATIVE_DEADLINE: Duration = Duration::from_secs(8);
static RECONCILIATION_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(super) async fn prepare(
    action: ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    cancellation: &CancellationToken,
    checkout: Option<Checkout>,
) -> (ApplyPatchAction, Reconciliation) {
    let mut state = Reconciliation {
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
        state.diagnostics.push(
            "checkout reconciliation requires a local environment with unrestricted reads".into(),
        );
        return (action, state);
    };
    let root = checkout.root.as_path();
    let analyzed = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("turn cancelled before reconciliation"),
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
    let (action, legacy_note) = if generated_writes {
        prepare_legacy_moves(action, ctx, environment, cancellation, &checkout).await
    } else {
        (action, None)
    };
    // The optional compatibility planner is not the authority. The
    // native exhaustive inventory independently diagnoses or repairs
    // remaining old spellings; only those results govern completion.
    if let Some(note) = legacy_note {
        tracing::debug!(%note, "compatibility path planner did not finish");
    }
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
                inventory::scan(&scan_root, &transitions, &impact.projected, &[])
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
        match completion::prepare(
            root.to_path_buf(), impact.transitions, std::mem::take(&mut scan.proven_directories),
            impact.rust_consumers,
        ).await {
            Ok(preparation) => state.completion = Some(preparation),
            Err(reason) => state.diagnostics.push(reason.into()),
        }
    }
    let mut candidate = None;
    if !scan.edits.is_empty() {
        let result = if !generated_writes {
            Err("a pre-tool hook governs the submitted patch; generated mutations were not admitted")
        } else if only_additions {
            Err(
                "operation holds an additions-only workspace lease; generated writes were not authorized",
            )
        } else {
            let args = codex_apply_patch::parse_patch(&action.patch);
            let mut excluded = action
                .changes()
                .keys()
                .filter_map(|path| relative_path(root, path))
                .collect::<BTreeSet<_>>();
            if let Ok(args) = args {
                excluded.extend(args.revision_guards.iter().filter_map(|guard| {
                    let endpoint = action.cwd.join(guard.path.to_str()?).ok()?;
                    relative_path(root, &endpoint)
                }));
            }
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
                let absolute = endpoint.to_abs_path().map_err(|_| "invalid patch endpoint")?;
                let parent = absolute.as_path().parent().ok_or("invalid patch endpoint")?;
                if relative_path(root, &endpoint).is_none()
                    || git_checkout(parent)?.as_deref() != checkout.git.then_some(root)
                {
                    return Err("an operation endpoint is outside the selected checkout");
                }
            }
            Ok(())
        }).await.map_err(|_| "checkout lookup could not complete")?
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
    if hunks.len() > FILE_LIMIT {
        return Err("submitted endpoint count exceeds the reconciliation budget");
    }
    let mut endpoints = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        endpoints.push(hunk.resolve_path(cwd).map_err(|_| "invalid patch endpoint")?);
        if let Hunk::UpdateFile { move_path: Some(destination), .. } = hunk {
            endpoints.push(cwd.join(destination.to_str().ok_or("non-Unicode move path")?)
                .map_err(|_| "invalid move destination")?);
        }
    }
    let cwd = cwd.to_abs_path().map_err(|_| "local patch directory unavailable")?;
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("turn cancelled before reconciliation"),
        result = tokio::time::timeout(NATIVE_DEADLINE, tokio::task::spawn_blocking(move || {
            let cwd = cwd.as_path();
            let cwd_checkout = git_checkout(cwd)?;
            let cwd_root = cwd_checkout.as_deref().unwrap_or(cwd);
            let mut owner = None;
            for endpoint in endpoints {
                let absolute = endpoint.to_abs_path().map_err(|_| "invalid patch endpoint")?;
                let parent = absolute.as_path().parent().ok_or("invalid patch endpoint")?;
                let root = match git_checkout(parent)? {
                    Some(root) => root,
                    None if cwd_checkout.is_none() && absolute.as_path().starts_with(cwd) => {
                        // Keep the existing bounded fallback for non-Git cwd.
                        cwd.to_path_buf()
                    }
                    None => return Err("an operation endpoint is outside the selected checkout"),
                };
                if relative_path(&root, &endpoint).is_none() {
                    return Err("an operation endpoint is outside the selected checkout");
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
            .map_err(|_| "checkout lookup could not complete")?,
    }
}

fn git_checkout(directory: &Path) -> Result<Option<PathBuf>, &'static str> {
    // Match the workspace gate's marker semantics and do not treat errors
    // as absence. Walking lexical parents also supports not-yet-created dirs.
    for root in directory.ancestors() {
        match std::fs::symlink_metadata(root.join(".git")) {
            Ok(_) => return Ok(Some(root.to_path_buf())),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err("owning checkout marker could not be inspected"),
        }
    }
    Ok(None)
}

async fn prepare_legacy_moves(
    action: ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    cancellation: &CancellationToken,
    checkout: &Checkout,
) -> (ApplyPatchAction, Option<String>) {
    // Ordinary patches, including deletes with no proven destination, do not
    // even probe for KDR. Never guess a move from an add/delete pair.
    if !action.changes().values().any(|change| {
        matches!(
            change,
            ApplyPatchFileChange::Update {
                move_path: Some(_),
                ..
            }
        )
    }) {
        return (action, None);
    }
    let planned = tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("turn cancelled"),
        result = tokio::time::timeout(DEADLINE, plan(&action, ctx, environment, checkout)) => {
            result.unwrap_or(Err("repair planning deadline exceeded"))
        }
    };
    match planned {
        Ok((candidate, incomplete)) => (
            candidate.unwrap_or(action),
            incomplete.then(|| "KDR source-path repair did not cover all eligible files.".into()),
        ),
        Err(reason) => (
            action,
            Some(format!("KDR source-path repair skipped: {reason}.")),
        ),
    }
}

async fn plan(
    action: &ApplyPatchAction,
    ctx: &ToolCtx,
    environment: &TurnEnvironment,
    checkout: &Checkout,
) -> Result<(Option<ApplyPatchAction>, bool), &'static str> {
    let turn = &ctx.turn;
    let policy = turn.file_system_sandbox_policy();
    // The planner is a local read-only child, not a route around executor visibility.
    if !cfg!(windows)
        || !policy.has_full_disk_read_access()
        || matches!(
            turn.permission_profile(),
            codex_protocol::models::PermissionProfile::External { .. }
        )
    {
        return Err("requires a local environment with unrestricted reads");
    }
    let hooks = ctx.session.hooks();
    let handler = match ctx.tool_name.to_string().as_str() {
        "exec_command" => HookToolName::exec_command(),
        "apply_patch" => HookToolName::apply_patch(),
        _ => HookToolName::bash(),
    };
    if [handler, HookToolName::apply_patch()]
        .iter()
        .any(|name| hooks.has_pre_tool_use_handler_for(name.name(), name.matcher_aliases()))
    {
        return Err("a pre-tool hook governs the submitted patch");
    }

    if !checkout.git {
        return Err("patch directory is not in a Git checkout");
    }
    let root = checkout.root.as_path();
    let root_text = root.to_str().ok_or("checkout path is not Unicode")?;
    let args =
        codex_apply_patch::parse_patch(&action.patch).map_err(|_| "patch cannot be extended")?;
    if args.hunks.len() > FILE_LIMIT || args.revision_guards.len() > FILE_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    let mut moves = Vec::new();
    let mut excluded = BTreeSet::new();
    for (source, change) in action.changes() {
        if let Some(relative) = relative_path(root, source) {
            excluded.insert(relative);
        }
        if let ApplyPatchFileChange::Update {
            move_path: Some(dest),
            ..
        } = change
        {
            // Overwrites, case-only renames and paths outside the selected
            // checkout don't provide a fresh unambiguous destination.
            let old =
                relative_path(root, source).ok_or("move is outside the selected checkout")?;
            let new = relative_path(root, dest).ok_or("move is outside the selected checkout")?;
            if path_key(&old) == path_key(&new) || action.destination_preimage(dest).is_some() {
                return Err("move does not have a fresh distinct destination");
            }
            excluded.insert(new.clone());
            moves.push((old, new));
        }
    }
    // The action map retains final changes; do not mistake a flattened
    // sequence of hunks for a set of independent one-to-one moves.
    if moves.len()
        != args
            .hunks
            .iter()
            .filter(|hunk| {
                matches!(
                    hunk,
                    codex_apply_patch::Hunk::UpdateFile {
                        move_path: Some(_),
                        ..
                    }
                )
            })
            .count()
    {
        return Err("patch does not contain independent moves");
    }
    let move_paths = moves
        .iter()
        .flat_map(|(old, new)| [path_key(old), path_key(new)])
        .collect::<BTreeSet<_>>();
    if move_paths.len() != 2 * moves.len() {
        return Err("patch does not contain independent moves");
    }
    let mut seen_move_paths = BTreeSet::new();
    for hunk in &args.hunks {
        let source = hunk
            .resolve_path(&action.cwd)
            .map_err(|_| "invalid patch endpoint")?;
        let dest = match hunk {
            codex_apply_patch::Hunk::UpdateFile {
                move_path: Some(path),
                ..
            } => Some(
                action
                    .cwd
                    .join(path.to_str().ok_or("move path is not Unicode")?)
                    .map_err(|_| "invalid patch endpoint")?,
            ),
            _ => None,
        };
        for endpoint in std::iter::once(source).chain(dest) {
            if let Some(path) = relative_path(root, &endpoint) {
                let key = path_key(&path);
                if move_paths.contains(&key) && !seen_move_paths.insert(key) {
                    return Err("another hunk also changes a move endpoint");
                }
            }
        }
    }
    for guard in &args.revision_guards {
        if let Some(path) = guard
            .path
            .to_str()
            .and_then(|path| action.cwd.join(path).ok())
            && let Some(relative) = relative_path(root, &path)
        {
            excluded.insert(relative);
        }
    }
    if excluded.len() > FILE_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    moves.sort_unstable();
    let request = serde_json::to_vec(&json!({
        "version": 1, "root": root_text,
        "moves": moves.iter().map(|(old, new)| json!({"from": old, "to": new})).collect::<Vec<_>>(),
        "exclude": &excluded,
    }))
    .map_err(|_| "cannot encode a repair request")?;
    if request.len() > INPUT_LIMIT {
        return Err("patch exceeds the repair input budget");
    }
    let response = run_kdr(root.to_path_buf(), request).await?;
    if response.version != 1
        || response.edits.len() > FILE_LIMIT
        || response
            .edits
            .iter()
            .map(|edit| edit.changes.len())
            .sum::<usize>()
            > REPLACEMENT_LIMIT
    {
        return Err("invalid KDR repair plan");
    }
    let incomplete = response.skipped.is_some();
    if response.edits.is_empty() {
        return Ok((None, incomplete));
    }

    let candidate = append_edits(action, ctx, environment, checkout, excluded, response.edits).await?;
    Ok((Some(candidate), incomplete))
}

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
        let label = path.inferred_native_path_string().replace('\\', "/");
        if label.contains(['\r', '\n']) {
            return Err("invalid operation preimage guard");
        }
        writeln!(
            guards,
            "*** Guard File: {label}\n*** Expect: sha256:{}",
            hex::encode(sha2::Sha256::digest(old.as_bytes())),
        )
            .map_err(|_| "cannot encode operation preimage guard")?;
    }
    let mut suffix = String::new();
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
            return Err("invalid KDR repair endpoint or source guard");
        }
        let target =
            codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root.join(&edit.path))
                .map_err(|_| "invalid KDR repair endpoint")?;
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
        endpoints.push(target_uri);
        // Native patch textual paths are absolute and use forward slashes on
        // Windows; JSON serialization keeps literal data out of patch syntax.
        let label = target
            .as_path()
            .to_str()
            .ok_or("invalid KDR repair endpoint")?;
        if label.contains(['\r', '\n']) {
            return Err("invalid KDR repair endpoint");
        }
        let label = if cfg!(windows) {
            label.replace('\\', "/")
        } else {
            label.into()
        };
        writeln!(suffix, "*** Update File: {label}").map_err(|_| "cannot encode repair patch")?;
        for change in edit.changes {
            if change.from.is_empty() || change.from == change.to || change.count != 1 {
                return Err("invalid KDR literal replacement");
            }
            let old =
                serde_json::to_string(&change.from).map_err(|_| "cannot encode repair patch")?;
            let new =
                serde_json::to_string(&change.to).map_err(|_| "cannot encode repair patch")?;
            writeln!(
                suffix,
                "@@ codex-replace 1 sha256:{}\n-{old}\n+{new}",
                edit.source_sha256
            )
            .map_err(|_| "cannot encode repair patch")?;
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
        codex_apply_patch::parse_patch(&combined).map_err(|_| "cannot encode repair patch")?;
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

fn path_key(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_owned()
    }
}

fn installed_launcher(excluded: Option<&Path>) -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    // Resolve only relative to KD4's installation or source build. Never run a
    // launcher or Python module from the checkout whose source is being edited.
    let executable = std::env::current_exe().ok();
    let bin = executable.as_deref().and_then(Path::parent);
    let install = bin.and_then(Path::parent);
    let install_parent = install.and_then(Path::parent);
    let source_parent = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3);
    let name = "kdr.cmd";
    [bin, install, install_parent, source_parent]
        .into_iter()
        .flatten()
        .flat_map(|parent| ["KDR", "kdr"].map(|name| parent.join(name)))
        .find_map(|root| {
            let root = root.canonicalize().ok()?;
            if excluded.is_some_and(|checkout| root.starts_with(checkout)) {
                return None;
            }
            // A recognized installation may be an ancestor of the selected
            // checkout. Check each resolved executable/module against both roots.
            let launcher = root.join(name);
            // Match kdr.cmd's grouped-first entrypoint selection. An unsafe or
            // incomplete grouped launcher must not be accepted via the flat runtime.
            let grouped = root.join("scripts/backend");
            let grouped_layout = grouped.join("kdr/__main__.py").try_exists().ok()?;
            let source = if grouped_layout { &grouped } else { &root };
            let mut sources = vec![
                launcher.clone(),
                source.join("kdr/__main__.py"),
                source.join("kdr/__init__.py"),
                source.join("rolloutdetect/__init__.py"),
                source.join("rolloutdetect/source_path_repair.py"),
            ];
            if grouped_layout {
                // The launcher adds this directory before importing rolloutdetect.
                sources.extend(["kdr.py", "rolloutdetect.py", "scripts.py"].map(|name| {
                    grouped.join("compat").join(name)
                }));
                sources.push(root.join("scripts/__init__.py"));
            }
            for path in sources {
                let resolved = path.canonicalize().ok()?;
                if !resolved.is_file()
                    || !resolved.starts_with(&root)
                    || excluded.is_some_and(|checkout| resolved.starts_with(checkout))
                {
                    return None;
                }
            }
            Some(launcher)
        })
}

pub(crate) fn benchmark_results_location() -> Option<PathBuf> {
    let launcher = installed_launcher(None)?;
    let root = launcher.parent()?;
    let results = root.join("benchmark-results");
    let resolved = results.canonicalize().ok()?;
    (resolved.is_dir() && resolved.starts_with(root)).then_some(resolved)
}

pub(crate) fn benchmark_session_results() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let path = PathBuf::from(std::env::var_os("KDR_BENCHMARK_RESULTS")?);
    if !path.is_absolute() || path.file_name()? != "benchmark-results" {
        return None;
    }
    let root = path.parent()?.canonicalize().ok()?;
    let archive = path.canonicalize().ok()?;
    (root.join("kdr.cmd").is_file()
        && archive.is_dir()
        && archive.parent() == Some(root.as_path()))
        .then_some(archive)
}

/// A native failure to observe a KDR diagnostic cannot become a successful
/// terminal just because the model stops. KDR owns writing and settling holds.
#[cfg(windows)]
pub(crate) fn pending_kdr_diagnostics(cwd: &Path, thread_id: &str) -> Option<serde_json::Value> {
    use std::fs;
    use std::io::Read;
    use std::os::windows::fs::MetadataExt;

    fn ordinary(path: &Path, directory: bool) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.file_attributes() & 0x400 == 0
                && if directory { meta.is_dir() } else { meta.is_file() }
        })
    }

    fn receipt_path(path: &Path, settled: bool) -> Option<PathBuf> {
        if !ordinary(path, false) {
            return None;
        }
        let mut text = String::new();
        fs::File::open(path).ok()?.take(16 * 1024 + 1).read_to_string(&mut text).ok()?;
        let path = PathBuf::from(if settled { text.strip_suffix('\n')? } else { &text });
        if !path.is_absolute()
            || (settled
                && (path.file_name().and_then(|name| name.to_str()) != Some("summary.json")
                    || !ordinary(&path, false)))
        {
            return None;
        }
        Some(path)
    }

    let benchmark = benchmark_session_results().and_then(|archive| {
        let path = PathBuf::from(std::env::var_os("KDR_BENCHMARK_RUN_WORKSPACE")?);
        let scope = path.canonicalize().ok()?;
        let scratch = archive.parent()?.join(".local").join("scratch");
        let owner = scope.parent()?;
        let name = scope.file_name()?.to_str()?;
        (owner.parent() == Some(scratch.as_path())
            && ordinary(&path, true)
            && ordinary(owner, true)
            && match owner.file_name()?.to_str()? {
                "benchmark-script" => name.starts_with("work-"),
                "benchmark-dispatch" => name.starts_with("kdr-benchmark-"),
                _ => false,
            })
            .then(|| scope.join("verification-work"))
    });
    let workspace = benchmark.or_else(|| {
        let archive = cwd.ancestors()
            .map(|root| root.join("benchmark-results"))
            .find(|archive| {
                let Some(root) = archive.parent() else { return false };
                root.join("kdr.cmd").is_file()
                    && (root.join("scripts/evidence/rolloutdetect/verification_capabilities.py").is_file()
                        || root.join("backend/rolloutdetect/verification_capabilities.py").is_file())
                    && ordinary(archive, true)
            })
            .or_else(benchmark_results_location)?;
        let verification = archive.join("verification");
        let thread_index = verification.join("by-thread");
        if !ordinary(&verification, true) || !ordinary(&thread_index, true) {
            return None;
        }
        Some(thread_index.join(thread_id))
    })?;

    let registered = match fs::symlink_metadata(&workspace) {
        Ok(_) if ordinary(&workspace, true) => fs::read_dir(&workspace).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        _ => None,
    };
    let mut receipts = Vec::new();
    let mut count = 0;
    let mut unreadable = registered.is_none();
    if let Some(entries) = registered {
        for (index, entry) in entries.enumerate() {
            let Ok(entry) = entry else {
                unreadable = true;
                break;
            };
            if index >= 4096 {
                unreadable = true;
                break;
            }
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("required") {
                continue;
            }
            if receipt_path(&path.with_extension("settled"), true).is_some() {
                continue;
            }
            count += 1;
            if receipts.len() < 8 {
                receipts.push(receipt_path(&path, false).unwrap_or(path));
            }
        }
    }
    if count == 0 && !unreadable {
        return None;
    }
    Some(serde_json::json!({
        "state": "incomplete",
        "pending": count,
        "receipts": receipts,
        "workspace": workspace,
        "unreadable": unreadable,
    }))
}

#[cfg(not(windows))]
pub(crate) fn pending_kdr_diagnostics(_cwd: &Path, _thread_id: &str) -> Option<serde_json::Value> {
    None
}

fn planner_launch(
    checkout: &Path,
) -> Result<(PathBuf, std::collections::HashMap<String, String>), &'static str> {
    let checkout = checkout
        .canonicalize()
        .map_err(|_| "cannot resolve the selected checkout")?;
    let launcher = installed_launcher(Some(&checkout))
        .ok_or("no KDR runtime was found outside the checkout being edited")?;
    let env = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let name = key.to_ascii_uppercase();
            if name == "PATH" {
                let paths = std::env::split_paths(&value).filter(|path| {
                    path.is_absolute()
                        && path
                            .canonicalize()
                            .is_ok_and(|path| !path.starts_with(&checkout))
                });
                return Some((key, std::env::join_paths(paths).ok()?.into_string().ok()?));
            }
            if name == "KDR_PYTHON" {
                // An explicit host interpreter is allowed; a turn-local or
                // checkout-relative interpreter is not a trusted runtime.
                let path = Path::new(&value);
                return (path.is_absolute()
                    && path
                        .canonicalize()
                        .is_ok_and(|path| !path.starts_with(&checkout)))
                .then(|| value.into_string().ok().map(|value| (key, value)))
                .flatten();
            }
            matches!(
                name.as_str(),
                "PATHEXT"
                    | "OS"
                    | "SYSTEMROOT"
                    | "WINDIR"
                    | "COMSPEC"
                    | "USERPROFILE"
                    | "LOCALAPPDATA"
                    | "APPDATA"
                    | "HOME"
                    | "XDG_DATA_HOME"
                    | "TEMP"
                    | "TMP"
                    | "TMPDIR"
                    | "SCOOP"
                    | "LANG"
                    | "LC_ALL"
            )
            .then(|| value.into_string().ok().map(|value| (key, value)))
            .flatten()
        })
        .collect();
    Ok((launcher, env))
}

async fn run_kdr(checkout: PathBuf, request: Vec<u8>) -> Result<RepairPlan, &'static str> {
    let (launcher, env) = tokio::task::spawn_blocking(move || planner_launch(&checkout))
        .await
        .map_err(|_| "KDR launcher lookup could not complete")??;
    let launcher = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(launcher)
        .map_err(|_| "invalid KDR launcher path")?;
    let cwd = launcher
        .as_path()
        .parent()
        .ok_or("KDR launcher has no working directory")?;

    // Run the fixed launcher from its trusted directory. No path or patch
    // content is interpolated into the command-interpreter payload.
    let system_root = env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("SYSTEMROOT"))
        .map(|(_, path)| Path::new(path))
        .filter(|path| path.is_absolute())
        .ok_or("Windows system directory is unavailable")?;
    let cmd = system_root.join("System32/cmd.exe");
    let program = cmd.to_str().ok_or("CMD path is not Unicode")?;
    let args = ["/d", "/s", "/v:off", "/c", r".\kdr.cmd path-repair"].map(str::to_owned);
    let codex_utils_pty::SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = codex_utils_pty::spawn_pipe_process(program, &args, cwd, &env, &None)
        .await
        .map_err(|_| "KDR planner could not be started")?;
    let input = async {
        session
            .writer_sender()
            .send(request)
            .await
            .map_err(|_| "KDR planner did not accept input")?;
        session
            .close_stdin_ordered()
            .await
            .map_err(|_| "KDR planner input did not close")
    };
    let exit = async {
        exit_rx
            .await
            .map_err(|_| "KDR planner exit status unavailable")
    };
    // The native pipe owner retains descendant cleanup if this future times out
    // or is cancelled. Drain both streams before consuming even a successful exit.
    let (_, output, _, code) = tokio::try_join!(
        input,
        collect(stdout_rx, OUTPUT_LIMIT),
        collect(stderr_rx, 16 * 1024),
        exit,
    )?;
    if code != 0 {
        return Err("KDR planner could not complete within its scope or budget");
    }
    serde_json::from_slice(&output).map_err(|_| "invalid KDR repair plan")
}

async fn collect(
    mut stream: mpsc::Receiver<Vec<u8>>,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let mut output = Vec::new();
    while let Some(chunk) = stream.recv().await {
        if chunk.len() > limit.saturating_sub(output.len()) {
            return Err("KDR planner exceeded its output budget");
        }
        output.extend(chunk);
    }
    Ok(output)
}

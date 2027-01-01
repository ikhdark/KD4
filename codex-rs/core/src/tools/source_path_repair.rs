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
mod checkout;
mod repair_patch;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::scoped_workspace_gate::NativeFootprint;
use crate::scoped_workspace_gate::WorkspaceLease;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::ToolCtx;
pub(super) use checkout::Checkout;
pub(super) use checkout::checkout_for_admission;
use checkout::OUTSIDE_CHECKOUT;
use checkout::check_endpoint_count;
use checkout::move_destination;
use checkout::relative_path;
use repair_patch::Edit;
use repair_patch::Replacement;
use repair_patch::append_edits;
use repair_patch::authorize_edit_endpoints;

const COVERAGE_NOT_PERSISTED: &str = "managed-patch coverage could not be persisted";
const EVIDENCE_NOT_SETTLED: &str = "managed-patch evidence could not be settled durably";
const CONSUMERS_NOT_CERTIFIED: &str = "External and dynamic consumers are not certified.";
const READBACK_HEADING: &str =
    "Dependency reconciliation: readback diagnostics (coverage limited to checkout-local static references; external and dynamic consumers are not certified):";
const REFERENCES_VERIFIED: &str =
    "Dependency reconciliation: verified within the supported checkout-local static reference scope; external and dynamic consumers are not certified.";
const POSTIMAGES_VERIFIED: &str =
    "Dependency reconciliation: verified exact postimages; no supported reference transition detected. Semantic consumers are not certified.";
const UNRELATED_DEPENDENCIES_HEADING: &str =
    "\nPre-existing unrelated dependencies (not changed):\n- ";

const FILE_LIMIT: usize = 64;
const REPLACEMENT_LIMIT: usize = 256;
pub(crate) const COVERAGE_INCOMPLETE: &str = "dependency_coverage_incomplete";
const RECONCILIATION_CANCELLED: &str = "turn cancelled before reconciliation";

const REPAIR_BUDGET_REFUSAL: &str = "automatic_repair_budget_exceeded";
const REPAIR_BUDGET_BLOCKED: &str =
    "Patch not started: the automatic repair plan exceeds its budget.";
const REPAIR_BUDGET_FIRST_FILE: &str = "First skipped file:";
const REPAIR_BUDGET_NEXT_ACTION: &str =
    "Include the remaining reference repairs as explicit guarded edits in the same patch, within the active authority.";
const REPAIR_BUDGET_FALLBACK: &str =
    "Automatic repairs were withheld because the repair plan exceeded its budget.";
const REPAIR_ENDPOINT_ADMISSION_CANCELLED: &str = "turn cancelled before repair endpoints were admitted";
const REPAIR_ENDPOINT_ADMISSION_TIMED_OUT: &str = "repair endpoints could not be admitted within the deadline";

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
    /// The first thing the check of the written files found, unlike a bound of the scan before.
    after_commit: Option<String>,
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
                    self.diagnostics.push(COVERAGE_NOT_PERSISTED.into());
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
        let known_diagnostics = self.diagnostics.len();
        if let Some(admission) = admission {
            match admission.finish(ctx.session.as_ref(), delta, applied, &self.diagnostics).await {
                Ok((diagnostics, gap)) => {
                    self.gap = self.gap.take().or(gap);
                    self.diagnostics.extend(diagnostics);
                }
                Err(error) => {
                    tracing::warn!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch evidence could not be settled");
                    self.gap.get_or_insert_with(|| CoverageGap::new(EVIDENCE_NOT_SETTLED));
                    self.diagnostics.push(EVIDENCE_NOT_SETTLED.into());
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
        if may_have_mutated {
            self.after_commit = self.diagnostics.get(known_diagnostics).cloned()
                .or_else(|| self.gap.as_ref().filter(|_| !known_gap).map(|gap| gap.0.clone()));
        }
        if !may_have_mutated {
            self.gap = None;
        } else if !known_gap && id.is_some() && let Some(gap) = &self.gap
            && let Err(error) = completion::record_gap(ctx, id, gap.clone()).await
        {
            tracing::warn!(target: "codex_core::tools::handlers::source_path_repair", %error, "managed-patch readback gap could not be persisted");
            self.diagnostics.push(COVERAGE_NOT_PERSISTED.into());
        }
        if !(managed || self.active || self.gap.is_some()) || (!may_have_mutated && self.diagnostics.is_empty()) {
            return None;
        }
        // Full integrity is only asserted for the declared static scope.
        let mut note = if let Some(gap) = &self.gap {
            let mut note = format!(
                "Dependency reconciliation incomplete: {}. {CONSUMERS_NOT_CERTIFIED}", gap.0,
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
                "{READBACK_HEADING}\n- {}",
                self.diagnostics.join("\n- "),
            )
        } else if self.reference_inventory {
            REFERENCES_VERIFIED.into()
        } else {
            POSTIMAGES_VERIFIED.into()
        };
        if !self.unrelated.is_empty() {
            note.push_str(UNRELATED_DEPENDENCIES_HEADING);
            note.push_str(&self.unrelated.join("\n- "));
        }
        Some(note)
    }

    pub(super) fn coverage_notice(&self) -> Option<serde_json::Value> {
        self.gap.as_ref().map(|gap| {
            let mut notice = serde_json::json!({"kind": COVERAGE_INCOMPLETE, "reason": gap});
            if let Some(found) = &self.after_commit {
                notice["after_commit"] = found.as_str().into();
            }
            notice
        })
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
    lease: &WorkspaceLease,
) -> Result<(ApplyPatchAction, Reconciliation), ToolFailure> {
    let mut state = Reconciliation {
        gap: None,
        after_commit: None,
        completion: None,
        scan: None,
        diagnostics: Vec::new(),
        active: false,
        reference_inventory: false,
        unrelated: Vec::new(),
    };
    // Without one checkout that owns every endpoint this is an ordinary patch.
    let Some(checkout) = checkout.filter(|_| !action.is_empty()) else {
        return Ok((action, state));
    };
    state.active = true;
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
            transitions::derive(root, &action)
        }) => analysis.unwrap_or(Err("checkout or operation analysis timed out")),
    };
    let mut impact = match analyzed {
        Ok(value) => value,
        Err(reason) => {
            state.diagnostics.push(reason.into());
            return Ok((action, state));
        }
    };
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
            // Without Git's answer the search is only wider, never narrower.
            if checkout.git && !transitions.is_empty()
                && let Ok(ignored) = codex_git_utils::ignored_directories(scan_root.clone()).await
            {
                impact.scope.exclude_ignored(&scan_root, ignored, &impact.projected);
            }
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
            return Ok((action, state));
        }
    };
    let generation = if !generated_writes {
        Err("a pre-tool hook governs the submitted patch; generated mutations were not admitted")
    } else if impact.omitted_names {
        Err("the reference inventory exceeded its bound; no generated edits were admitted")
    } else if only_additions {
        Err("operation holds an additions-only workspace lease; generated writes were not authorized")
    } else {
        Ok(())
    };
    if let Some(first) = scan.skipped_repairs.first() {
        // Only refuse an otherwise admissible automatic repair. An edit that
        // the caller, hook, lease or assignment owns exclusively stays so.
        let authority = match generation {
            Err(reason) => Err(reason),
            Ok(()) => {
                let paths = scan.edits.iter().map(|edit| edit.path.as_str())
                    .chain(scan.skipped_repairs.iter().map(|edit| edit.path.as_str()));
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => Err(REPAIR_ENDPOINT_ADMISSION_CANCELLED),
                    result = tokio::time::timeout(
                        NATIVE_DEADLINE, authorize_edit_endpoints(&action, ctx, environment, &checkout, paths),
                    ) => result.unwrap_or(Err(REPAIR_ENDPOINT_ADMISSION_TIMED_OUT)),
                }.map(|_| ())
            }
        };
        match authority {
            Ok(()) => {
                let mut failure = ToolFailure::handler_refusal(
                    ToolFailureCode::InvalidInput,
                    format!("{REPAIR_BUDGET_BLOCKED} {REPAIR_BUDGET_FIRST_FILE} {:?}.", first.path),
                    REPAIR_BUDGET_REFUSAL,
                );
                failure.safe_next_actions.push(REPAIR_BUDGET_NEXT_ACTION.into());
                if let Some(details) = &mut failure.details {
                    details["skipped_files"] = scan.skipped_repairs.len().into();
                    details["first_skipped"] = serde_json::json!(first);
                }
                return Err(failure);
            }
            Err(reason) => {
                // Preserve the explicit-only route without publishing a
                // successful partial automatic repair.
                state.diagnostics.push(format!("{REPAIR_BUDGET_FALLBACK} {reason}"));
                scan.discard_edits();
            }
        }
    }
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
    let mut candidate = None;
    if !scan.edits.is_empty() {
        let result = if let Err(reason) = generation {
            Err(reason)
        } else {
            let edits = scan.edits.clone();
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err("turn cancelled before generated guards could be admitted"),
                result = tokio::time::timeout(NATIVE_DEADLINE, async {
                    claim_generated(lease, root, &edits).await?;
                    append_edits(&action, ctx, environment, &checkout, edits).await
                }) => {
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
    Ok((candidate.unwrap_or(action), state))
}

const GENERATED_FILES_HELD: &str =
    "another operation holds a file that a generated edit would change; only the submitted patch was applied";

const GENERATED_FILES_UNNAMEABLE: &str =
    "a generated edit would change a linked or ambiguously named file, which cannot be reserved on its own; only the submitted patch was applied";

/// The patch was admitted for the files it names. Generated edits change others, which another patch or
/// a receipt can hold at the same time.
async fn claim_generated(
    lease: &WorkspaceLease, root: &Path, edits: &[Edit],
) -> Result<(), &'static str> {
    if lease.is_exclusive() {
        return Ok(());
    }
    let paths = edits.iter().map(|edit| root.join(&edit.path)).collect::<Vec<_>>();
    let more = NativeFootprint::resolve(root, root, &paths).await.ok_or(GENERATED_FILES_UNNAMEABLE)?;
    lease.try_extend(&more).then_some(()).ok_or(GENERATED_FILES_HELD)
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

//! Owns bounded aggregation of independent preparation conflicts.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::hash::BuildHasher;

use crate::ApplyPatchError;
use crate::PreflightEndpointFailure;
use crate::counted_replace;

#[derive(Default)]
pub(super) struct ConflictReport {
    pub(super) text: String,
    omitted: usize,
}

pub(crate) const MAX_CONFLICT_BYTES: usize = 32 * 1024;

impl ConflictReport {
    pub(super) fn push(&mut self, message: &str) {
        // Leave space for the omitted count, even after a full first entry.
        const MAX_BYTES: usize = MAX_CONFLICT_BYTES - 64;
        const TRUNCATED: &str = "\n[conflict truncated; read the target for exact source]";
        if self.omitted > 0 {
            self.omitted += 1;
        } else if self.text.is_empty() && message.len() > MAX_BYTES {
            self.text.push_str(&message[..message.floor_char_boundary(MAX_BYTES - TRUNCATED.len())]);
            self.text.push_str(TRUNCATED);
        } else if message.len() > MAX_BYTES.saturating_sub(self.text.len() + 2) {
            self.omitted += 1;
        } else {
            if !self.text.is_empty() {
                self.text.push_str("\n\n");
            }
            self.text.push_str(message);
        }
    }

    pub(super) fn finish(mut self) -> String {
        if self.omitted > 0 {
            let _ = write!(self.text, "\n[{} additional conflicts omitted]", self.omitted);
        }
        self.text
    }
}

#[derive(Default)]
pub(crate) struct PreflightConflicts {
    pub(super) rejected: Vec<PreflightEndpointFailure>,
    pub(super) blocked_sources: HashSet<usize>,
    errors: Vec<ApplyPatchError>,
    guard_conflicts: Option<super::RevisionGuardConflicts>,
    // Index the first occurrence, not a second copy of every rendered message.
    first_by_fingerprint: HashMap<u64, usize>,
    report: ConflictReport,
    pub(super) stale_locations: counted_replace::StaleLocations,
}

impl PreflightConflicts {
    pub(super) fn record_guards(&mut self, result: Result<(), ApplyPatchError>) -> Result<(), ApplyPatchError> {
        match result {
            Err(ApplyPatchError::PreflightRejected { error, rejected, guard_conflicts }) => {
                self.rejected.extend(rejected);
                self.guard_conflicts = guard_conflicts;
                self.push(*error, false);
                Ok(())
            }
            Err(error @ ApplyPatchError::RevisionGuardMismatch(_)) => {
                self.push(error, false);
                Ok(())
            }
            other => other,
        }
    }

    pub(super) fn push(&mut self, error: ApplyPatchError, independent: bool) {
        let message = error.to_string();
        let fingerprint = self.first_by_fingerprint.hasher().hash_one(&message);
        if let Some(&first) = self.first_by_fingerprint.get(&fingerprint) {
            // Fingerprints only select where to check; a collision must not
            // suppress distinct recovery evidence. Equal messages have the
            // same fingerprint and cannot occur before this index.
            if independent
                && self.errors[first..]
                    .iter()
                    .any(|prior| prior.to_string() == message)
            {
                return;
            }
        } else {
            self.first_by_fingerprint.insert(fingerprint, self.errors.len());
        }
        self.report.push(&message);
        self.errors.push(error);
    }
}

pub(crate) fn finish_preflight(mut failures: PreflightConflicts) -> Result<(), ApplyPatchError> {
    let rejected = failures.rejected;
    let mut error = match failures.errors.len() {
        0 => return Ok(()),
        1 => match failures.errors.remove(0) {
            ApplyPatchError::ComputeReplacements(message) if message.len() > MAX_CONFLICT_BYTES => {
                ApplyPatchError::ComputeReplacements(failures.report.finish())
            }
            ApplyPatchError::RevisionGuardMismatch(message) if message.len() > MAX_CONFLICT_BYTES => {
                ApplyPatchError::RevisionGuardMismatch(failures.report.finish())
            }
            error => error,
        },
        _ => {
            let report = format!(
                "Patch preflight found {} conflicts; no files were changed.\n{}",
                failures.errors.len(),
                failures.report.finish()
            );
            // Keep the typed mismatches in declaration order. Without them the
            // retry receipt reports no observed source, which costs a re-read
            // round trip that the single-conflict path does not need.
            let non_utf8 = failures.errors.iter().all(|error| matches!(error, ApplyPatchError::NonUtf8(_)));
            let revision_guard_mismatch = failures.errors.iter()
                .any(ApplyPatchError::is_revision_guard_mismatch);
            let mismatches = failures.errors.into_iter()
                .filter_map(|failure| match failure {
                    ApplyPatchError::PatchContextMismatch(mismatch) => Some(mismatch),
                    _ => None,
                })
                .collect::<Vec<_>>();
            if non_utf8 {
                ApplyPatchError::NonUtf8(report)
            } else if mismatches.is_empty() && !revision_guard_mismatch {
                ApplyPatchError::ComputeReplacements(report)
            } else {
                ApplyPatchError::MultiplePatchConflicts {
                    report,
                    mismatches,
                    revision_guard_mismatch,
                }
            }
        }
    };
    match &mut error {
        ApplyPatchError::RevisionGuardMismatch(report)
        | ApplyPatchError::MultiplePatchConflicts { report, revision_guard_mismatch: true, .. } => {
            failures.stale_locations.append_to(report);
        }
        _ => {}
    }
    if rejected.is_empty() && failures.guard_conflicts.is_none() {
        Err(error)
    } else {
        Err(ApplyPatchError::PreflightRejected {
            error: Box::new(error),
            rejected,
            guard_conflicts: failures.guard_conflicts,
        })
    }
}

//! Owns charging a matched entry to the limits on what a walk returns.

use std::io;
use std::ops::ControlFlow;

use codex_utils_path_uri::PathUri;

use super::RESPONSE_BYTES_STOP;
use crate::WalkEntry;
use crate::WalkEntryKind;
use crate::WalkOutcome;
use crate::walk::entry::WalkEntryMetadata;
use crate::walk::options::WalkOptions;
use crate::walk::response::WalkResponseBudget;
use crate::walk::response::WalkStopReason;
use crate::walk::response::push_walk_diagnostic;

const FILE_SIZE_UNAVAILABLE: &str = "file size unavailable from enumeration; byte total is partial";
const ENTRY_METADATA_UNAVAILABLE: &str = "entry metadata unavailable from enumeration; no additional probe performed";

pub(super) struct EntryDelivery<'o> {
    options: &'o WalkOptions,
    matching_files_only: bool,
    returned_entries: usize,
}

impl<'o> EntryDelivery<'o> {
    pub(super) fn new(options: &'o WalkOptions, matching_files_only: bool) -> Self {
        Self { options, matching_files_only, returned_entries: 0 }
    }

    /// Break names the limit that this entry does not fit.
    pub(super) fn deliver(
        &mut self,
        outcome: &mut WalkOutcome,
        response_budget: &mut WalkResponseBudget,
        path: &PathUri,
        kind: WalkEntryKind,
        metadata: WalkEntryMetadata,
    ) -> io::Result<ControlFlow<(WalkStopReason, usize)>> {
        let Self { options, matching_files_only, returned_entries } = self;
        // Directories that include patterns do not return are still
        // traversed below.
        if kind == WalkEntryKind::File || !*matching_files_only {
            // Misses never reach this budget. Stop at the first match it
            // cannot hold, leaving this directory partially examined.
            if *matching_files_only && *returned_entries == options.max_entries {
                return Ok(ControlFlow::Break((WalkStopReason::EntryLimit, options.max_entries)));
            }
            if let Some(summary) = &mut outcome.summary
                && kind == WalkEntryKind::File
            {
                summary.files += 1;
                if let Some(details) = &metadata.details {
                    summary.file_bytes = summary
                        .file_bytes
                        .checked_add(details.size)
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "aggregate file byte total exceeds u64",
                            )
                        })?;
                } else if !push_walk_diagnostic(
                    outcome,
                    response_budget,
                    path.clone(),
                    FILE_SIZE_UNAVAILABLE.into(),
                ) {
                    return Ok(ControlFlow::Break(RESPONSE_BYTES_STOP));
                }
            }
            *returned_entries += 1;
            let details = if options.include_metadata {
                metadata.details
            } else {
                None
            };
            let metadata_error = (options.include_metadata
                && !options.summary_only
                && details.is_none())
            .then(|| {
                ENTRY_METADATA_UNAVAILABLE.to_string()
            });
            if !options.summary_only {
                let entry = WalkEntry {
                    path: path.clone(),
                    kind,
                    metadata: details,
                    metadata_error,
                };
                if !response_budget.try_push(&entry) {
                    return Ok(ControlFlow::Break(RESPONSE_BYTES_STOP));
                }
                outcome.entries.push(entry);
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

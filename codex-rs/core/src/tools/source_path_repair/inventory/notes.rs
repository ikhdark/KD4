//! Owns collecting bounded diagnostics while a checkout is analyzed.

use super::RepairBudgetLimit;
use super::SkippedRepair;
use super::SourceScope;
use super::case_keys::valid_path;
use super::super::CoverageGap;

const DIAGNOSTIC_LIMIT: usize = 48;

#[derive(Default)]
pub(super) struct Notes {
    entries: Vec<String>,
    overflow: usize,
    pub(super) gap: Option<CoverageGap>,
    pub(super) skipped_repairs: Vec<SkippedRepair>,
    pub(super) unresolved: bool,
}

impl Notes {
    pub(super) fn valid_projection(&mut self, path: &str) -> bool {
        if valid_path(path) {
            return true;
        }
        self.gap(path, "projected endpoint is not portable");
        false
    }

    pub(super) fn within_projection_budget(
        &mut self, path: &str, text: &str, remaining: usize, scope: &SourceScope,
    ) -> bool {
        if text.len() <= scope.image_limit(path).min(remaining) {
            return true;
        }
        self.gap(path, "projected postimage exceeds per-file or remaining byte budget");
        false
    }

    pub(super) fn add(&mut self, text: String) {
        if self.entries.len() < DIAGNOSTIC_LIMIT {
            self.entries.push(text);
        } else {
            self.overflow += 1;
        }
    }

    pub(super) fn at(&mut self, path: &str, detail: &str) {
        self.unresolved = true;
        self.notice(path, detail);
    }

    pub(super) fn notice(&mut self, path: &str, detail: &str) {
        fn bounded(value: &str) -> String {
            const WIDTH: usize = 300;
            if value.chars().nth(WIDTH).is_none() {
                value.to_owned()
            } else {
                let prefix: String = value.chars().take(WIDTH).collect();
                format!("{prefix}…")
            }
        }
        let path = bounded(path);
        let detail = bounded(detail);
        self.add(format!("{path:?}: {detail}"));
    }

    pub(super) fn gap(&mut self, path: &str, detail: &str) {
        // This survives diagnostic sampling and advisory name matches.
        self.gap.get_or_insert_with(|| CoverageGap::new(detail));
        self.at(path, detail);
    }

    pub(super) fn skip_repair(&mut self, path: &str, limit: RepairBudgetLimit) {
        // A proven repair omission survives both unrelated coverage gaps and
        // diagnostic sampling. No other scan limitation proves this.
        self.skipped_repairs.push(SkippedRepair { path: path.to_owned(), limit });
        self.gap(path, limit.diagnostic());
    }

    pub(super) fn finish(mut self) -> Vec<String> {
        if self.overflow != 0 {
            self.entries.push(format!(
                "{} additional reference diagnostics omitted (diagnostic limit {})",
                self.overflow, DIAGNOSTIC_LIMIT
            ));
        }
        self.entries
    }
}

pub(super) fn detail(path: &str, source: &str, offset: usize, message: &str, notes: &mut Notes) {
    notes.unresolved = true;
    advisory_detail(path, source, offset, message, notes);
}

pub(super) fn advisory_detail(path: &str, source: &str, offset: usize, message: &str, notes: &mut Notes) {
    if notes.entries.len() == DIAGNOSTIC_LIMIT {
        notes.overflow += 1;
        return;
    }
    let line = source.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1;
    notes.notice(path, &format!("line {line}: {message}"));
}

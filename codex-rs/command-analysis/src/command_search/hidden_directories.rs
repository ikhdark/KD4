//! Owns the notice about hidden directories that a search skipped.

use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use crate::command_syntax::is_rg_program;
use super::SearchDiagnosticBudget;
use super::rg_arguments::RgArgumentRoles;

pub fn skipped_hidden_rg_directories_with_cancellation(
    script: &str,
    cwd: &Path,
    cancellation: CancellationToken,
) -> Vec<PathBuf> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(25);
    let Some(argv) = codex_shell_command::validation::standalone_argv(script) else {
        return Vec::new();
    };
    if !argv.first().is_some_and(|program| is_rg_program(program)) {
        return Vec::new();
    }
    let roles = RgArgumentRoles::parse(&argv);
    if !roles.searches || roles.hidden || roles.hidden_advice_has_unmodeled_filters {
        return Vec::new();
    }
    // A hidden directory at rg's depth limit cannot expose a searched file:
    // its first possible file is one level deeper. Explicit roots are depth 0
    // and are already traversed by rg even when they are hidden.
    if roles.max_depth.is_some_and(|depth| depth <= 1) {
        return Vec::new();
    }
    let roots = roles.search_roots(&argv, cwd);
    // Match ripgrep's ignore walk with the hidden filter disabled so that the
    // only paths we suggest are directories the ignore rules let us reach.
    // Prune at the first hidden directory; this is not a second content search.
    let observations = std::sync::Arc::new(std::sync::Mutex::new((
        SearchDiagnosticBudget {
            remaining: 2048,
            deadline,
            cancellation: cancellation.clone(),
        },
        std::collections::BTreeSet::new(),
    )));
    'roots: for root in roots {
        if cancellation.is_cancelled() || Instant::now() >= deadline {
            break;
        }
        if !root.is_dir() {
            continue;
        }
        let for_filter = observations.clone();
        let mut walk = ignore::WalkBuilder::new(root);
        if !roles.no_ignore_dot {
            walk.add_custom_ignore_filename(".rgignore");
        }
        walk.hidden(false)
            .max_depth(roles.max_depth.map(|depth| depth - 1))
            .ignore(!roles.no_ignore_dot)
            .parents(!roles.no_ignore_parent)
            .git_ignore(!roles.no_ignore_vcs)
            .git_exclude(!roles.no_ignore_exclude && !roles.no_ignore_vcs)
            .git_global(!roles.no_ignore_global && !roles.no_ignore_vcs)
            .require_git(!roles.no_require_git)
            .current_dir(cwd)
            .filter_entry(move |entry| {
                let (budget, found) = &mut *for_filter
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if budget.check().is_err() || found.len() >= 16 {
                    return true; // Yield to the loop below so it can stop.
                }
                if entry.depth() != 0
                    && entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry.file_name().to_string_lossy().starts_with('.')
                {
                    if entry.file_name() != ".git" {
                        found.insert(entry.path().to_path_buf());
                    }
                    return false;
                }
                true
            });
        for entry in walk.build() {
            let (budget, found) = &mut *observations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if entry.is_err() {
                let _ = budget.check();
            }
            if !budget.has_capacity() || found.len() >= 16 {
                break 'roots;
            }
        }
    }
    let (_, found) = &mut *observations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    std::mem::take(found).into_iter().collect()
}

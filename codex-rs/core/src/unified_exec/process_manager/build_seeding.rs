//! Seeds the cold target directories of an admitted launch before its Cargo commands start.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_build_seed::CargoBuild;
use codex_build_seed::CargoLaunch;
use codex_build_seed::SeedOutcome;
use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::program_name;

use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::unified_exec::UnifiedExecContext;

/// A script that touches these selects a place or flags that its Cargo command does not show.
const SELECTING_VARIABLES: [&str; 3] = ["cargo_", "rustflags", "rustup_toolchain"];

/// The Cargo commands of one launch that compile something.
#[derive(Default)]
pub(crate) struct CargoCommands(Vec<(Vec<String>, PathBuf)>);

impl CargoCommands {
    pub(crate) fn of(contents: &LaunchContents, cwd: &Path, command_text: &str) -> Self {
        let text = command_text.to_ascii_lowercase();
        if !text.contains("cargo") || SELECTING_VARIABLES.iter().any(|name| text.contains(name)) {
            return Self::default();
        }
        Self(contents.commands.iter()
            .filter(|found| {
                (found.class.is_check() || found.class == CommandClass::Run)
                    && !found.place.managed
                    && found.place.selected.is_empty()
                    && found.argv.first().is_some_and(|program| program_name(program) == "cargo")
            })
            .map(|found| (found.argv.clone(), found.place.directory(cwd)))
            .collect())
    }

    /// Best effort: a build that receives nothing compiles everything, as it did before.
    pub(super) async fn seed(
        self,
        environment: &HashMap<String, String>,
        approval: &ExecApprovalRequirement,
        context: &UnifiedExecContext,
    ) {
        // Nothing of a command that still needs a decision may reach its target directory.
        if self.0.is_empty() || !matches!(approval, ExecApprovalRequirement::Skip { .. }) {
            return;
        }
        let environment = environment.clone();
        let home = context.turn.config.codex_home.to_path_buf();
        let stop = StopOnDrop(Arc::default());
        let stopped = Arc::clone(&stop.0);
        let seeded = tokio::task::spawn_blocking(move || {
            self.0.iter()
                .filter_map(|(argv, directory)| {
                    let build = CargoBuild::of(&CargoLaunch { argv, directory, environment: &environment })?;
                    match codex_build_seed::seed(&build, &home, &stopped) {
                        Ok(SeedOutcome::Seeded(report)) => Some(report),
                        Ok(SeedOutcome::NotCold | SeedOutcome::NoDonor) => None,
                        Err(error) => {
                            tracing::debug!(%error, "build seeding stopped");
                            None
                        }
                    }
                })
                .collect::<Vec<_>>()
        }).await;
        drop(stop);
        for report in seeded.unwrap_or_default() {
            context.session.record_diagnostic("build_seed", serde_json::json!({
                "turn_id": context.turn.sub_id, "call_id": context.call_id, "seed": report,
            })).await;
        }
    }
}

/// Ends the copying when the launch is cancelled.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
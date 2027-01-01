//! Observation-only build lifetimes shared by local sessions in the same checkout.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::LaunchContents;
use tokio::sync::watch;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_inventory::ObservationStatus;

codex_protocol::wire_status!(BuildStatus {
    Busy => "busy",
    Released => "released",
    Unknown => "unknown",
});

#[derive(Eq, Hash, PartialEq)]
pub(crate) struct Scope {
    owner: String,
    home: PathBuf,
    checkout: PathBuf,
}

// The index confers no process access. Its values are weak: only live ledgers,
// registrations and bounded subscribers retain observations.
static CHECKOUTS: LazyLock<Mutex<HashMap<Scope, Weak<Activity>>>> =
    LazyLock::new(Mutex::default);

impl Scope {
    pub(crate) async fn for_launch(
        context: &UnifiedExecContext,
        environment: &TurnEnvironment,
        cwd: &Path,
        contents: &LaunchContents,
    ) -> Option<Self> {
        // The duplicate-build refusal applies only to a standalone managed
        // recipe. Lifetime observation also covers direct builds, including
        // Cargo with a separate target directory, without changing admission.
        let mut directories = contents.commands.iter().filter(|work| {
            work.class.only_compiles() || (work.place.managed && work.class == CommandClass::Tooling)
        }).map(|work| work.place.directory(cwd)).collect::<Vec<_>>();
        if directories.is_empty() {
            return None;
        }
        directories.sort_unstable();
        directories.dedup();
        let scope = Self::current(&context.session, &context.turn, environment).await?;
        for directory in directories {
            if directory != environment.native_cwd().as_path()
                && context.session.services.git_workspace.resolve_workspace_root(&directory)
                    .await.ok()?? != scope.checkout
            {
                return None;
            }
        }
        Some(scope)
    }

    pub(crate) async fn current(
        session: &Session,
        turn: &TurnContext,
        environment: &TurnEnvironment,
    ) -> Option<Self> {
        // An observer never supplies a workdir or names another thread.
        // Canonical checkout roots distinguish linked worktrees and aliases.
        let checkout = session.services.git_workspace
            .resolve_workspace_root(environment.native_cwd().as_path()).await.ok()??;
        Some(Self {
            owner: environment.owner_id(),
            home: turn.config.codex_home.as_path().to_owned(),
            checkout,
        })
    }

    pub(super) fn started(self, process: &Arc<UnifiedExecProcess>) -> Registration {
        let mut index = CHECKOUTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        index.retain(|_, activity| activity.strong_count() != 0);
        let entry = index.entry(self).or_default();
        let activity = entry.upgrade().unwrap_or_else(|| {
            let activity = Arc::new(Activity(watch::Sender::new(Builds::default())));
            *entry = Arc::downgrade(&activity);
            activity
        });
        activity.0.send_modify(|builds| builds.active += 1);
        Registration { activity, process: Arc::downgrade(process) }
    }

    pub(crate) async fn observe(&self, wait: bool) -> BuildStatus {
        let activity = CHECKOUTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self).and_then(Weak::upgrade);
        let Some(activity) = activity else {
            return BuildStatus::Unknown;
        };
        // Subscribe before inspecting the current value. An overlapping build
        // stays in the same channel even if the first publisher exits.
        let mut changes = activity.0.subscribe();
        loop {
            let status = changes.borrow_and_update().status();
            if !wait || status != BuildStatus::Busy {
                return status;
            }
            if changes.changed().await.is_err() {
                return BuildStatus::Unknown;
            }
        }
    }
}

#[derive(Default)]
struct Builds {
    active: usize,
    uncertain: bool,
}

impl Builds {
    fn status(&self) -> BuildStatus {
        if self.active != 0 {
            BuildStatus::Busy
        } else if self.uncertain {
            BuildStatus::Unknown
        } else {
            BuildStatus::Released
        }
    }
}

pub(crate) struct Activity(watch::Sender<Builds>);

/// Starts before Begin delivery and follows exactly one execution into its
/// ledger. Never prolong process custody or infer exit from a cancelled wait.
pub(crate) struct Registration {
    pub(crate) activity: Arc<Activity>,
    process: Weak<UnifiedExecProcess>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let released = self.process.upgrade().is_some_and(|process| {
            process.observed_state().observation_status() == ObservationStatus::Exited
        });
        self.activity.0.send_modify(|builds| {
            builds.active -= 1;
            builds.uncertain |= !released;
        });
    }
}

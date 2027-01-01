//! Observation-only build lifetimes shared by local sessions in the same checkout.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::LaunchContents;
use tokio::sync::watch;
use tokio::time::Instant;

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

/// One build that a session of this runtime started.
#[derive(Clone)]
pub(crate) struct Build {
    id: u64,
    pub(crate) command: String,
    /// The thread that the user works with, also for a build by one of its agents.
    pub(crate) session: String,
    pub(crate) started: Instant,
}

/// A build that is about to start, and the checkout that it reads.
pub(crate) struct Launch {
    scope: Scope,
    command: String,
    session: String,
}

impl Launch {
    pub(crate) async fn of(
        context: &UnifiedExecContext,
        environment: &TurnEnvironment,
        cwd: &Path,
        contents: &LaunchContents,
        command: &str,
    ) -> Option<Self> {
        Some(Self {
            scope: Scope::for_launch(context, environment, cwd, contents).await?,
            command: crate::unified_exec::process_inventory::command_preview(command),
            session: crate::session::candidate::root_thread(&context.session).await,
        })
    }

    pub(super) fn started(self, process: &Arc<UnifiedExecProcess>) -> Registration {
        static NEXT_BUILD: AtomicU64 = AtomicU64::new(0);
        let Self { scope, command, session } = self;
        let id = NEXT_BUILD.fetch_add(1, Ordering::Relaxed);
        let build = Build { id, command, session, started: Instant::now() };
        let mut index = CHECKOUTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        index.retain(|_, activity| activity.strong_count() != 0);
        let entry = index.entry(scope).or_default();
        let activity = entry.upgrade().unwrap_or_else(|| {
            let activity = Arc::new(Activity(watch::Sender::new(Builds::default())));
            *entry = Arc::downgrade(&activity);
            activity
        });
        activity.0.send_modify(|builds| builds.active.push(build));
        Registration { activity, process: Arc::downgrade(process), id }
    }
}

impl Scope {
    async fn for_launch(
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

    fn activity(&self) -> Option<Arc<Activity>> {
        CHECKOUTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self).and_then(Weak::upgrade)
    }

    /// The state of the tracked builds and those that run, in the order of their start.
    pub(crate) fn now(&self) -> (BuildStatus, Vec<Build>) {
        self.activity().map_or_else(
            || (BuildStatus::Unknown, Vec::new()),
            |activity| { let builds = activity.0.borrow(); (builds.status(), builds.active.clone()) },
        )
    }

    /// Returns when no tracked build runs.
    pub(crate) async fn released(&self) -> BuildStatus {
        let Some(activity) = self.activity() else {
            return BuildStatus::Unknown;
        };
        // Subscribe before inspecting the current value. An overlapping build
        // stays in the same channel even if the first publisher exits.
        let mut changes = activity.0.subscribe();
        loop {
            let status = changes.borrow_and_update().status();
            if status != BuildStatus::Busy {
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
    active: Vec<Build>,
    uncertain: bool,
}

impl Builds {
    fn status(&self) -> BuildStatus {
        if !self.active.is_empty() {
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
    id: u64,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let released = self.process.upgrade().is_some_and(|process| {
            process.observed_state().observation_status() == ObservationStatus::Exited
        });
        self.activity.0.send_modify(|builds| {
            builds.active.retain(|build| build.id != self.id);
            builds.uncertain |= !released;
        });
    }
}

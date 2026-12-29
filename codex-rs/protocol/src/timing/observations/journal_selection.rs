//! Decides whether this process records observations, in which directory.

use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

pub(super) struct JournalSelection {
    pub(super) requested: bool,
    pub(super) directory: Option<PathBuf>,
    pub(super) create_at_home: bool,
}

static APP_SERVER_SELECTION: OnceLock<JournalSelection> = OnceLock::new();

/// A process owning a single runtime home records automatically. Inherit an
/// authorized explicit destination; a path alone does not redirect recording.
/// Shared embedded-runtime handles must not select or drain this process lane.
pub fn configure_process(codex_home: &Path) {
    let _ = APP_SERVER_SELECTION.get_or_init(|| {
        let override_dir = environment_selection()
            .directory
            .as_ref()
            .filter(|path| path.is_absolute())
            .cloned();
        JournalSelection {
            requested: true,
            create_at_home: override_dir.is_none(),
            directory: Some(override_dir.unwrap_or_else(|| codex_home.join("runtime/observations"))),
        }
    });
}

/// The benchmark script and the code mode host choose a destination this way.
fn environment_selection() -> &'static JournalSelection {
    static ENVIRONMENT_SELECTION: OnceLock<JournalSelection> = OnceLock::new();
    ENVIRONMENT_SELECTION.get_or_init(|| {
        let requested = std::env::var("CODEX_RUNTIME_OBSERVATIONS").as_deref() == Ok("1");
        JournalSelection {
            requested,
            directory: requested
                .then(|| std::env::var_os("CODEX_RUNTIME_OBSERVATIONS_DIR"))
                .flatten()
                .map(PathBuf::from),
            create_at_home: false,
        }
    })
}

pub(super) fn selection() -> &'static JournalSelection {
    APP_SERVER_SELECTION.get().unwrap_or_else(|| environment_selection())
}

/// Where this process keeps its observation journals, once one is selected.
pub fn journal_directory() -> Option<&'static Path> {
    let selection = selection();
    let directory = selection.directory.as_deref().filter(|path| path.is_absolute())?;
    static HOME_DIRECTORY_READY: OnceLock<bool> = OnceLock::new();
    if selection.create_at_home
        && !*HOME_DIRECTORY_READY.get_or_init(|| std::fs::create_dir_all(directory).is_ok())
    {
        return None;
    }
    Some(directory)
}

/// Identifies the local producer, not a particular successful observation.
#[derive(Clone, Copy, Debug)]
pub struct JournalIdentity {
    pub pid: u32,
    pub clock_id: &'static str,
    pub home_relative: bool,
}

/// A path-free locator for the selected journal family. Appending this
/// identity to a rollout neither opens journal files nor confirms retention.
pub fn journal_identity() -> Option<JournalIdentity> {
    journal_directory()?;
    Some(JournalIdentity {
        pid: std::process::id(),
        clock_id: super::super::process_clock_domain_id(),
        home_relative: selection().create_at_home,
    })
}

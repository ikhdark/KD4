//! Owns the folders of a run: its isolated home and its workspace, and how long they stay.

use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;

const TEMPORARY_PREFIX: &str = "kd4-offline-turn-";
/// How long the folders of a run that did not complete stay.
const KEPT_FOR: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// The child's whole KD4 state, never an existing home, and the folder its tools work in.
pub(super) struct RunFolders {
    /// Holds what the caller did not name.
    temporary: Option<PathBuf>,
    pub(super) home: PathBuf,
    pub(super) workspace: PathBuf,
}

impl RunFolders {
    pub(super) fn create(home: Option<&Path>, workspace: Option<&Path>) -> anyhow::Result<Self> {
        let temporary = if home.is_some() && workspace.is_some() {
            None
        } else {
            remove_old_runs();
            let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            let path = std::env::temp_dir()
                .join(format!("{TEMPORARY_PREFIX}{started}-{}", std::process::id()));
            std::fs::create_dir(&path)
                .with_context(|| format!("could not create {}", path.display()))?;
            Some(dunce::canonicalize(path)?)
        };
        let mut folders =
            Self { temporary, home: PathBuf::new(), workspace: PathBuf::new() };
        folders.home = match home {
            Some(home) => {
                std::fs::create_dir_all(home)?;
                anyhow::ensure!(
                    std::fs::read_dir(home)?.next().is_none(),
                    "--home must be a new or empty folder: {}",
                    home.display()
                );
                dunce::canonicalize(home)?
            }
            None => folders.new_folder("home")?,
        };
        folders.workspace = match workspace {
            Some(workspace) => workspace.to_path_buf(),
            None => folders.new_folder("workspace")?,
        };
        Ok(folders)
    }

    fn new_folder(&self, name: &str) -> anyhow::Result<PathBuf> {
        let path = self.temporary.as_deref().context("a run without a temporary folder")?.join(name);
        std::fs::create_dir(&path)?;
        Ok(path)
    }

    /// Leaves the folders where they are, for a look at a run that did not complete.
    pub(super) fn keep(mut self) -> serde_json::Value {
        self.temporary = None;
        serde_json::json!({"home": self.home, "workspace": self.workspace})
    }
}

impl Drop for RunFolders {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary
            && let Err(error) = std::fs::remove_dir_all(path)
        {
            eprintln!("could not remove {}: {error}", path.display());
        }
    }
}

/// Another run may remove the same folder at the same time, and nothing depends on the result.
fn remove_old_runs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > KEPT_FOR));
        if old && entry.file_name().to_string_lossy().starts_with(TEMPORARY_PREFIX) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

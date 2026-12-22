//! Conservative, bounded presence checks shared by deletion and optional GC.
use std::io;
use std::path::Path;

pub const RECOVERABLE_DELETE_PREFIX: &str = "thread-delete-v2-";

/// On-disk batch layout shared by the deletion owner and conservative rollout GC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteStageKind {
    LegacyIndexed,
    LegacyUnindexed,
    SqliteBacked,
    SqliteLess,
    Committed,
}

impl DeleteStageKind {
    pub const OWNER_FILE: &str = ".owner";
    pub const ALL: [Self; 5] = [
        Self::LegacyIndexed,
        Self::LegacyUnindexed,
        Self::SqliteBacked,
        Self::SqliteLess,
        Self::Committed,
    ];

    pub const fn directory_name(self) -> &'static str {
        match self {
            Self::LegacyIndexed => "indexed",
            Self::LegacyUnindexed => "unindexed",
            Self::SqliteBacked => "sqlite-backed",
            Self::SqliteLess => "sqlite-less",
            Self::Committed => "committed",
        }
    }

    pub fn is_directory_name(name: &std::ffi::OsStr) -> bool {
        Self::ALL.iter().any(|kind| name == kind.directory_name())
    }
}

/// Call while owning rollout moves. This does not recover or reacquire locks.
/// Unknown layouts defer optional reclamation; resolved committed-only stages
/// do not. Errors likewise must never be interpreted as proven deletion.
pub async fn has_recoverable_delete_staging(home: &Path) -> io::Result<bool> {
    let mut entries = match tokio::fs::read_dir(home).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut visited = 0;
    while let Some(entry) = entries.next_entry().await? {
        visited += 1;
        if visited > 4096 {
            return Ok(true);
        }
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with("thread-delete-")
        {
            continue;
        }
        if !entry.file_type().await?.is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with(RECOVERABLE_DELETE_PREFIX)
        {
            return Ok(true);
        }
        let mut children = tokio::fs::read_dir(entry.path()).await?;
        while let Some(child) = children.next_entry().await? {
            visited += 1;
            if visited > 4096 {
                return Ok(true);
            }
            let name = child.file_name();
            let kind = child.file_type().await?;
            if name == DeleteStageKind::OWNER_FILE && kind.is_file() {
                continue;
            }
            if name == DeleteStageKind::Committed.directory_name() && kind.is_dir() {
                continue;
            }
            // Indexed stages require a DB witness, which GC deliberately does
            // not own. Unindexed and unknown stages are recoverable/uncertain.
            return Ok(true);
        }
    }
    Ok(false)
}


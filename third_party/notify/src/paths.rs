use crate::{Error, Result};
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub(crate) struct WatchPath {
    pub(crate) absolute: PathBuf,
    pub(crate) requested: PathBuf,
    pub(crate) user_data: Option<u64>,
}

impl WatchPath {
    pub(crate) fn new(path: &Path, user_data: Option<u64>) -> Result<Self> {
        Ok(Self {
            absolute: absolute_path(path)?,
            requested: path.to_path_buf(),
            user_data,
        })
    }
}

pub(crate) fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }

    // A drive prefix without a root (e.g. C:folder) discards the base of a
    // PathBuf::join. Resolve it using Win32's per-drive current directory.
    #[cfg(windows)]
    if matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) {
        return std::path::absolute(path)
            .map_err(|error| Error::io(error).add_path(path.to_path_buf()));
    }

    Ok(env::current_dir().map_err(Error::io)?.join(path))
}

pub(crate) fn reported_path(root_absolute: &Path, root_requested: &Path, path: &Path) -> PathBuf {
    debug_assert!(
        path.starts_with(root_absolute),
        "reported_path called with path outside root: root={}, path={}",
        root_absolute.display(),
        path.display()
    );

    match path.strip_prefix(root_absolute) {
        Ok(relative) if !relative.as_os_str().is_empty() => root_requested.join(relative),
        _ => root_requested.to_path_buf(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn drive_relative_watch_is_anchored_without_changing_reported_path() {
        let cwd = env::current_dir().unwrap();
        let Some(std::path::Component::Prefix(prefix)) = cwd.components().next() else {
            panic!("expected a Windows current-directory prefix");
        };
        let drive = match prefix.kind() {
            std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => drive,
            _ => panic!("test requires a local drive current directory"),
        };
        let drive_relative = PathBuf::from(format!("{}:folder", char::from(drive)));
        let watch = WatchPath::new(&drive_relative, Some(82)).unwrap();
        assert!(watch.absolute.is_absolute());
        // Canonicalizing would require the child to exist; anchoring must not.
        assert_eq!(watch.absolute, cwd.join("folder"));
        assert_eq!(watch.requested, drive_relative);
        assert_eq!(watch.user_data, Some(82));
        assert_eq!(absolute_path(&watch.requested).unwrap(), watch.absolute);
        let ordinary = Path::new(r"nested\relative");
        let joined = cwd.join(ordinary);
        assert_eq!(
            absolute_path(ordinary).unwrap().as_os_str(),
            joined.as_os_str()
        );
        assert_eq!(
            absolute_path(&joined).unwrap().as_os_str(),
            joined.as_os_str()
        );
    }
}


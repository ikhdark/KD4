//! Owns making a new rollout's directory entries durable.

use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

// A file sync alone does not persist its name or freshly created date directories.
// Do this once per writer lifetime, never on every append or ordinary flush.
pub(in crate::recorder) fn sync_rollout_namespace(path: &Path) -> std::io::Result<()> {
    for directory in path
        .ancestors()
        .skip(1)
        .filter(|path| !path.as_os_str().is_empty())
    {
        // Windows directory flushing is best effort, matching artifact publication.
        let result = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000)
            .open(directory)
            .and_then(|file| file.sync_all());
        // The walk reaches ancestors this writer never created. An unreadable
        // one or a filesystem without directory sync cannot be fixed by
        // retrying, so it must not fail every later durable barrier. A missing
        // directory still fails.
        if let Err(error) = result
            && !matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Unsupported
                    | std::io::ErrorKind::InvalidInput
            )
        {
            return Err(error);
        }
    }
    Ok(())
}

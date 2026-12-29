use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::InstallContext;
use crate::canonical_absolute_path;

const RG_FILE_NAME: &str = "rg.exe";
const BUNDLED_RG_SHA256: Option<&str> = option_env!("KD4_BUNDLED_RG_SHA256");

impl InstallContext {
    /// Select the helper of the package. Only unpinned builds may fall back to
    /// PATH. Hold the returned file through all child launches.
    pub fn rg_command_for_launch(&self) -> std::io::Result<(PathBuf, Option<std::fs::File>)> {
        let command = self.package_path_dir()
            .map(|(_, dir)| dir.join(RG_FILE_NAME))
            .filter(|path| path.is_file())
            .map(AbsolutePathBuf::into_path_buf)
            .unwrap_or_else(|| PathBuf::from(RG_FILE_NAME));
        if command.is_relative() && BUNDLED_RG_SHA256.is_some() {
            let (path, lease) = self.open_bundled_rg()?;
            return Ok((path, Some(lease)));
        }
        Ok((command, None))
    }

    /// Open only a trusted bundled helper, never a PATH-resolved executable.
    /// Keep the file open until the child is launched.
    pub fn open_bundled_rg(&self) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
        use std::io::Error;
        use std::io::ErrorKind;
        use std::os::windows::fs::OpenOptionsExt;

        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        options.share_mode(1); // No write/delete through process launch.
        if let Some(path) = self.trusted_bundled_rg() {
            let lease = options.open(path.as_path())?;
            return Ok((path.into_path_buf(), lease));
        }
        if let Some(expected) = BUNDLED_RG_SHA256 {
            use sha2::Digest;
            use std::io::Read;
            use std::os::windows::fs::MetadataExt;

            let exe = std::env::current_exe()?.canonicalize()?;
            let path = exe.with_file_name("codex-rg.exe");
            // Open the entry itself, never a redirected executable. Verify
            // the exact file held under the launch lease, even after admission.
            let mut lease = options.custom_flags(0x0020_0000).open(&path)?; // FILE_FLAG_OPEN_REPARSE_POINT
            let metadata = lease.metadata()?;
            if !metadata.is_file() || metadata.file_attributes() & 0x400 != 0
                || metadata.len() > 128 * 1024 * 1024
            {
                return Err(Error::new(ErrorKind::InvalidData, "invalid bundled ripgrep file"));
            }
            let mut hash = sha2::Sha256::new();
            let mut buffer = [0_u8; 32768];
            loop {
                let n = lease.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            if hex::encode(hash.finalize()) != expected {
                return Err(Error::new(ErrorKind::InvalidData, "bundled ripgrep digest mismatch"));
            }
            return Ok((path, lease));
        }
        Err(Error::new(ErrorKind::NotFound, "no trusted bundled ripgrep"))
    }

    /// Native read-only search must not execute a PATH-resolved program.
    /// Only the helper inside the running executable's own package is eligible.
    /// Resolve links only within that layout.
    fn trusted_bundled_rg(&self) -> Option<AbsolutePathBuf> {
        let (root, dir) = self.package_path_dir()?;
        let dir = canonical_absolute_path(dir.as_path())?;
        if dir == *root || !dir.as_path().starts_with(root.as_path()) {
            return None;
        }
        let helper = dir.join(RG_FILE_NAME);
        let metadata = std::fs::symlink_metadata(helper.as_path()).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let path = canonical_absolute_path(helper.as_path())?;
        (path.parent().as_ref() == Some(&dir)).then_some(path)
    }

    /// The package root and its directory of helpers for the PATH.
    fn package_path_dir(&self) -> Option<(&AbsolutePathBuf, &AbsolutePathBuf)> {
        let layout = self.package_layout.as_ref()?;
        Some((&layout.package_dir, layout.path_dir.as_ref()?))
    }
}

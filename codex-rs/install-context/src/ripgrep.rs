use std::path::PathBuf;

use codex_utils_absolute_path::AbsolutePathBuf;

use crate::InstallContext;
use crate::InstallMethod;
use crate::canonical_absolute_path;

#[cfg(windows)]
const BUNDLED_RG_SHA256: Option<&str> = option_env!("KD4_BUNDLED_RG_SHA256");

impl InstallContext {
    /// Select the package or legacy command. Use rg_command_for_launch when
    /// executing it so a flat publisher build keeps its verified helper open.
    pub fn rg_command(&self) -> PathBuf {
        if let Some(package_layout) = &self.package_layout
            && let Some(path_dir) = &package_layout.path_dir
        {
            let bundled_rg = path_dir.join(default_rg_command());
            if bundled_rg.is_file() {
                return bundled_rg.into_path_buf();
            }
        }

        if let InstallMethod::Standalone {
            resources_dir: Some(resources_dir),
            ..
        } = &self.method
        {
            let bundled_rg = resources_dir.join(default_rg_command());
            if bundled_rg.is_file() {
                return bundled_rg.into_path_buf();
            }
        }

        default_rg_command()
    }

    /// Preserve package and managed-release precedence. Only unpinned builds
    /// may fall back to PATH. Hold the returned file through all child launches.
    pub fn rg_command_for_launch(&self) -> std::io::Result<(PathBuf, Option<std::fs::File>)> {
        let command = self.rg_command();
        #[cfg(windows)]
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

        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // No write/delete through process launch.
        }
        if let Some(path) = self.trusted_bundled_rg() {
            let lease = options.open(path.as_path())?;
            return Ok((path.into_path_buf(), lease));
        }
        #[cfg(windows)]
        if let Some(expected) = BUNDLED_RG_SHA256 {
            use sha2::Digest;
            use std::io::Read;
            use std::os::windows::fs::MetadataExt;
            use std::os::windows::fs::OpenOptionsExt;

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
    /// Only the helper inside the running executable's own package or
    /// managed release is eligible. Resolve links only within that layout.
    pub fn trusted_bundled_rg(&self) -> Option<AbsolutePathBuf> {
        let in_directory = |root: &AbsolutePathBuf, dir: &AbsolutePathBuf| {
            let dir = canonical_absolute_path(dir.as_path())?;
            if dir == *root || !dir.as_path().starts_with(root.as_path()) {
                return None;
            }
            let helper = dir.join(default_rg_command());
            let metadata = std::fs::symlink_metadata(helper.as_path()).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let path = canonical_absolute_path(helper.as_path())?;
            (path.parent().as_ref() == Some(&dir)).then_some(path)
        };
        if let Some(layout) = &self.package_layout
            && let Some(dir) = &layout.path_dir
            && let Some(helper) = in_directory(&layout.package_dir, dir)
        {
            return Some(helper);
        }
        if let InstallMethod::Standalone {
            release_dir, resources_dir: Some(dir),
        } = &self.method
        {
            return in_directory(release_dir, dir);
        }
        None
    }
}

fn default_rg_command() -> PathBuf {
    PathBuf::from(if cfg!(windows) { "rg.exe" } else { "rg" })
}

//! Preflight and failure cleanup for direct exports into caller-selected output trees.

use anyhow::Context;
use anyhow::Result;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

/// Public exports own a fresh tree; refusing reused output avoids retired schemas
/// and prevents postprocessing unrelated files supplied by the caller.
pub(super) fn ensure_fresh_output_dir(out_dir: &Path, extension: &str) -> Result<()> {
    fn reject_link(path: &Path, info: &fs::Metadata) -> Result<()> {
        #[cfg(windows)]
        let linked = std::os::windows::fs::MetadataExt::file_attributes(info) & 0x400 != 0;
        #[cfg(not(windows))]
        let linked = info.is_symlink();
        anyhow::ensure!(!linked, "linked schema output is not supported: {}", path.display());
        Ok(())
    }
    match fs::symlink_metadata(out_dir) {
        Ok(info) => reject_link(out_dir, &info)?,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    {
        let mut directories = vec![out_dir.to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let path = entry.path();
                reject_link(&path, &entry.metadata()?)?;
                if kind.is_dir() {
                    directories.push(path);
                } else {
                    anyhow::ensure!(
                        path.extension().is_none_or(|value| !value.eq_ignore_ascii_case(extension)),
                        "schema output tree already contains {extension} files: {}", path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

pub(super) fn with_output_attempt(
    root: &Path,
    run: impl FnOnce(&mut OutputAttempt<'_>) -> Result<()>,
) -> Result<()> {
    let mut attempt = OutputAttempt {
        root,
        files: Vec::new(),
        directories: Vec::new(),
        ensured_directories: HashSet::new(),
    };
    match run(&mut attempt) {
        Ok(()) => Ok(()),
        Err(error) => {
            let cleanup_errors = attempt.cleanup();
            if cleanup_errors.is_empty() {
                Err(error)
            } else {
                Err(error).context(format!(
                    "Failed to clean up schema output: {}",
                    cleanup_errors.join("; "),
                ))
            }
        }
    }
}

pub(super) struct OutputAttempt<'a> {
    root: &'a Path,
    files: Vec<PathBuf>,
    directories: Vec<PathBuf>,
    ensured_directories: HashSet<PathBuf>,
}

impl OutputAttempt<'_> {
    pub(super) fn ensure_subdir(&mut self, relative_path: &Path) -> Result<()> {
        if relative_path.as_os_str().is_empty() || self.ensured_directories.contains(relative_path) {
            return Ok(());
        }
        let parent = relative_path
            .parent()
            .context("expected a relative schema directory")?;
        self.ensure_subdir(parent)?;
        let path = self.root.join(relative_path);
        match fs::create_dir(&path) {
            Ok(()) => self.directories.push(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                anyhow::ensure!(
                    fs::symlink_metadata(&path)?.is_dir(),
                    "schema output directory is not a real directory: {}",
                    path.display(),
                );
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to create output directory {}", path.display())
                });
            }
        }
        self.ensured_directories.insert(relative_path.to_owned());
        Ok(())
    }

    pub(super) fn create_file(&mut self, relative_path: &Path) -> Result<fs::File> {
        if let Some(parent) = relative_path.parent() {
            self.ensure_subdir(parent)?;
        }
        let path = self.root.join(relative_path);
        // Do not truncate any caller-owned file that appeared after the initial
        // fresh-tree check. Only a successfully reserved path belongs to us.
        let output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("Failed to create {}", path.display()))?;
        self.files.push(path);
        Ok(output)
    }

    fn cleanup(self) -> Vec<String> {
        let mut errors = Vec::new();
        for path in self.files.into_iter().rev() {
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != ErrorKind::NotFound
            {
                errors.push(format!("{}: {error}", path.display()));
            }
        }
        for path in self.directories.into_iter().rev() {
            if let Err(error) = fs::remove_dir(&path)
                && !matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                )
            {
                errors.push(format!("{}: {error}", path.display()));
            }
        }
        errors
    }
}

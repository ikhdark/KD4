//! Gitignore parsing without host-side I/O: every read uses the selected filesystem.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use codex_utils_path_uri::PathUri;
use ignore::gitignore::Gitignore;
use ignore::gitignore::GitignoreBuilder;

use crate::ExecutorFileSystem;
use crate::FileSystemSandboxContext;
use crate::ReadDirectoryOutcome;
use crate::walk::entry::WalkDirectoryEntry;

const MAX_ANCESTORS: usize = 64;
const MAX_IGNORE_FILE_BYTES: usize = 256 * 1024;
const MAX_IGNORE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct WalkIgnoreRules {
    matcher: Gitignore,
    parent: Option<Arc<Self>>,
}

impl WalkIgnoreRules {
    /// The nearest rule file with a match decides, as in Git. Only the entry
    /// itself is matched: the walker prunes ignored directories below the root
    /// and never re-evaluates directories above it, so an explicitly selected
    /// root inside an ignored directory is listed (as with rg/fd), and a nested
    /// negated directory pattern cannot re-include a parent file's matches.
    pub(crate) fn is_ignored(&self, path: &PathUri, is_directory: bool) -> bool {
        let native = path.to_path_buf();
        let mut rules = Some(self);
        while let Some(current) = rules {
            let matched = current.matcher.matched(&native, is_directory);
            if !matched.is_none() {
                return matched.is_ignore();
            }
            rules = current.parent.as_deref();
        }
        false
    }
}

struct DirectoryRules {
    repository: PathUri,
    rules: Option<Arc<WalkIgnoreRules>>,
}

pub(crate) struct WalkGitignore {
    /// Directories inside a repository; outside one nothing is recorded.
    directories: HashMap<PathUri, DirectoryRules>,
    repository_case: HashMap<PathUri, Option<bool>>,
    remaining_bytes: usize,
    /// Rule-file defects Git tolerates, reported once instead of failing the walk.
    problems: Vec<(PathUri, String)>,
}

fn ignore_error(path: &PathUri, error: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!(
        "cannot apply gitignore rules at {path}: {error}; retry without gitignore filtering for an unfiltered listing"
    ))
}

/// Contention with a concurrent native patch capture is transient: keep it
/// retryable instead of advising an unfiltered listing.
fn probe_error(path: &PathUri, error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::WouldBlock {
        return io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("cannot apply gitignore rules at {path} yet: {error}; retry the same listing"),
        );
    }
    ignore_error(path, error)
}

impl WalkGitignore {
    /// Probe the literal marker on the selected filesystem. Case-folding a
    /// listed name cannot establish a repository on a case-sensitive directory.
    pub(crate) async fn is_repository_root<F: ExecutorFileSystem + ?Sized>(
        file_system: &F,
        directory: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> io::Result<bool> {
        let marker = directory
            .join(".git")
            .map_err(|error| ignore_error(directory, error))?;
        match file_system.get_metadata(&marker, sandbox).await {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(probe_error(&marker, error)),
        }
    }

    pub(crate) async fn new<F: ExecutorFileSystem + ?Sized>(
        file_system: &F,
        root: &PathUri,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> io::Result<Self> {
        let mut ancestors = Vec::new();
        let mut in_repository = false;
        for directory in root.ancestors() {
            if ancestors.len() == MAX_ANCESTORS {
                return Err(ignore_error(root, "ancestor limit exceeded"));
            }
            let repository_root =
                Self::is_repository_root(file_system, &directory, sandbox).await?;
            ancestors.push(directory);
            if repository_root {
                in_repository = true;
                break;
            }
        }
        let mut state = Self {
            directories: HashMap::new(),
            repository_case: HashMap::new(),
            remaining_bytes: MAX_IGNORE_BYTES,
            problems: Vec::new(),
        };
        // The outermost ancestor is the nearest repository; nothing above it is
        // read, and outside a repository no ancestor is.
        if in_repository {
            for (depth, directory) in ancestors.into_iter().rev().enumerate() {
                state
                    .enter_directory(
                        file_system,
                        &directory,
                        depth == 0,
                        /*ignore_file_possible*/ true,
                        sandbox,
                    )
                    .await?;
            }
        }
        Ok(state)
    }

    /// Tolerated rule-file defects observed since the previous call.
    pub(crate) fn take_problems(&mut self) -> Vec<(PathUri, String)> {
        std::mem::take(&mut self.problems)
    }

    /// Enter a directory that the walk listed. The listing says which markers
    /// can be missing without another read.
    pub(crate) async fn enter_listed_directory<F: ExecutorFileSystem + ?Sized>(
        &mut self,
        file_system: &F,
        directory: &PathUri,
        batch: &ReadDirectoryOutcome<WalkDirectoryEntry>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> io::Result<Option<Arc<WalkIgnoreRules>>> {
        // An incomplete listing cannot prove either marker absent.
        let incomplete_listing = batch.limit_reached
            || batch.entries.iter().any(|entry| matches!(entry, WalkDirectoryEntry::Error { .. }));
        let marker = batch
            .entries
            .iter()
            .find(|entry| entry.sort_name().eq_ignore_ascii_case(".git"))
            .map(WalkDirectoryEntry::sort_name);
        let repository_root = if marker == Some(".git") {
            Ok(true)
        } else if marker.is_some() || incomplete_listing {
            Self::is_repository_root(
                file_system, directory, sandbox,
            ).await
        } else {
            Ok(false)
        };
        let ignore_file_possible = incomplete_listing
            || batch.entries.iter().any(|entry| {
                entry.sort_name().eq_ignore_ascii_case(".gitignore")
            });
        match repository_root {
            Ok(repository_root) => self
                .enter_directory(
                    file_system,
                    directory,
                    repository_root,
                    ignore_file_possible,
                    sandbox,
                )
                .await,
            Err(error) => Err(error),
        }
    }

    /// `repository_root` marks a nested repository (`.git` in its listing):
    /// as in Git and ripgrep, rules from outside it do not apply inside it.
    /// `ignore_file_possible` is false only when a complete listing has no
    /// `.gitignore`, leaving nothing to read.
    pub(crate) async fn enter_directory<F: ExecutorFileSystem + ?Sized>(
        &mut self,
        file_system: &F,
        directory: &PathUri,
        repository_root: bool,
        ignore_file_possible: bool,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> io::Result<Option<Arc<WalkIgnoreRules>>> {
        if let Some(rules) = self.directories.get(directory) {
            return Ok(rules.rules.clone());
        }
        let (repository, parent) = if repository_root {
            (directory.clone(), None)
        } else {
            let Some(parent) = directory.parent().and_then(|path| self.directories.get(&path))
            else {
                // Outside every repository no rule file is read or applied.
                return Ok(None);
            };
            (parent.repository.clone(), parent.rules.clone())
        };
        let path = directory
            .join(".gitignore")
            .map_err(|error| ignore_error(directory, error))?;
        let bytes = if ignore_file_possible {
            let limit = MAX_IGNORE_FILE_BYTES.min(self.remaining_bytes);
            match file_system
                .read_file_bounded_confined(&path, directory, limit, sandbox)
                .await
            {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => {
                    return Err(ignore_error(
                        &path,
                        "ignore-file byte budget exceeded or file changed while reading",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(probe_error(&path, error)),
            }
        } else {
            None
        };
        let rules = if let Some(bytes) = bytes {
            self.remaining_bytes -= bytes.len();
            let git_case = match self.repository_case.get(&repository) {
                Some(case) => *case,
                None => {
                    let result = file_system.gitignore_case_sensitive(&repository, sandbox).await;
                    let case = match result {
                        Ok(Some(case)) => Some(case),
                        uncertain => {
                            let detail = uncertain.err().map_or_else(
                                || "selected executor cannot query Git policy".to_owned(),
                                |error| error.to_string(),
                            );
                            self.problems.push((repository.clone(), format!(
                                "core.ignoreCase unavailable ({detail}); falling back to directory case policy"
                            )));
                            None
                        }
                    };
                    self.repository_case.insert(repository.clone(), case);
                    case
                }
            };
            let case_sensitive = match git_case {
                Some(case) => case,
                None => file_system.directory_case_sensitive(directory, sandbox).await
                    .map_err(|error| probe_error(directory, error))?
                    .unwrap_or(true),
            };
            match self.parse_rules(directory, &path, &bytes, case_sensitive) {
                Some(matcher) => Some(Arc::new(WalkIgnoreRules { matcher, parent })),
                None => parent,
            }
        } else {
            parent
        };
        self.directories.insert(directory.clone(), DirectoryRules {
            repository,
            rules: rules.clone(),
        });
        Ok(rules)
    }

    /// Git reads rule files as bytes: UTF-16 files are inert, undecodable bytes
    /// never match a Windows name, and an invalid pattern never matches. Mirror
    /// that instead of failing the listing, but report what was not applied.
    fn parse_rules(
        &mut self,
        directory: &PathUri,
        path: &PathUri,
        bytes: &[u8],
        case_sensitive: bool,
    ) -> Option<Gitignore> {
        if bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
            self.problems.push((
                path.clone(),
                "UTF-16 ignore file not applied: Git reads ignore files as UTF-8, so its rules take no effect".into(),
            ));
            return None;
        }
        let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        let source = path.to_path_buf();
        let mut builder = GitignoreBuilder::new(directory.to_path_buf());
        // Use the selected filesystem's directory policy, not the host OS.
        let _ = builder.case_insensitive(!case_sensitive);
        let mut invalid_lines = 0usize;
        let mut first_invalid = None;
        for (index, raw) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
            let line = if let Some(line) = raw.strip_suffix(b"\n") {
                line.strip_suffix(b"\r").unwrap_or(line)
            } else {
                raw
            };
            let result = std::str::from_utf8(line)
                .map_err(|error| format!("invalid UTF-8: {error}"))
                .and_then(|line| {
                    builder.add_line(Some(source.clone()), line)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = result {
                invalid_lines += 1;
                if first_invalid.is_none() {
                    first_invalid = Some(format!("line {}: {error}", index + 1));
                }
            }
        }
        if let Some(first_invalid) = first_invalid {
            self.problems.push((
                path.clone(),
                format!("{invalid_lines} invalid gitignore line(s) not applied; {first_invalid}"),
            ));
        }
        match builder.build() {
            Ok(matcher) => (!matcher.is_empty()).then_some(matcher),
            Err(error) => {
                self.problems
                    .push((path.clone(), format!("gitignore rules not applied: {error}")));
                None
            }
        }
    }
}

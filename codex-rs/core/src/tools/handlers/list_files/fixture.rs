use std::collections::BTreeMap;
use codex_file_system::CopyOptions;
use codex_file_system::CreateDirectoryOptions;
use codex_file_system::ExecutorFileSystem;
use codex_file_system::ExecutorFileSystemFuture;
use codex_file_system::FileMetadata;
use codex_file_system::FileSystemReadStream;
use codex_file_system::FileSystemSandboxContext;
use codex_file_system::ReadDirectoryEntry;
use codex_file_system::ReadDirectoryOutcome;
use codex_file_system::RemoveOptions;
use codex_file_system::WalkDirectoryEntry;
use codex_file_system::WalkEntryMetadata;
use codex_file_system::WalkFileMetadata;
use codex_utils_path_uri::PathUri;

// Reuse the native walk's filters, cutoffs, summaries and output budget.
// This backend exposes only the bounded no-follow operation used by that walk.
pub(super) struct FixtureListing(pub(super) &'static codex_sandboxing::RetrievalFixture);

fn unsupported<'a, T: 'a>() -> ExecutorFileSystemFuture<'a, T> {
    Box::pin(async { Err(std::io::ErrorKind::Unsupported.into()) })
}

impl ExecutorFileSystem for FixtureListing {
    fn read_directory_bounded_no_follow_for_walk<'a>(
        &'a self,
        path: &'a PathUri,
        max_entries: usize,
        include_metadata: bool,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
        Box::pin(async move {
            let native = path.inferred_native_path_string();
            let relative = std::path::Path::new(&native)
                .strip_prefix(self.0.root())
                .ok()
                .and_then(|path| path.to_str())
                .ok_or(std::io::ErrorKind::NotFound)?;
            let directory = self.0.scope(if relative.is_empty() { "." } else { relative })
                .ok_or(std::io::ErrorKind::NotFound)?;
            let files = self.0.files();
            if files.contains_key(&directory) {
                return Err(std::io::ErrorKind::NotADirectory.into());
            }
            let prefix = if directory.is_empty() { directory } else { format!("{directory}/") };
            let mut children = BTreeMap::new();
            let mut limit_reached = false;
            for (key, text) in files.range(prefix.clone()..) {
                let Some(relative) = key.strip_prefix(&prefix) else { break };
                let (name, is_directory) = relative.split_once('/')
                    .map_or((relative, false), |(name, _)| (name, true));
                if children.contains_key(name) {
                    continue;
                }
                if children.len() == max_entries {
                    limit_reached = true;
                    break;
                }
                children.insert(name, WalkDirectoryEntry::Entry {
                    file_name: name.to_string(),
                    metadata: Some(WalkEntryMetadata {
                        is_directory,
                        is_file: !is_directory,
                        is_symlink: false,
                        details: include_metadata.then(|| Box::new(WalkFileMetadata {
                            size: if is_directory { 0 } else { text.len() as u64 },
                            created_at_ms: None,
                            modified_at_ms: None,
                            readonly: Some(true),
                            is_symlink: false,
                        })),
                    }),
                });
            }
            Ok(ReadDirectoryOutcome {
                entries_examined: children.len(),
                entries: children.into_values().collect(),
                limit_reached,
            })
        })
    }

    fn canonicalize<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, PathUri> {
        unsupported()
    }

    fn read_file<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<u8>> {
        unsupported()
    }

    fn read_file_stream<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileSystemReadStream> {
        unsupported()
    }

    fn write_file<'a>(
        &'a self,
        _: &'a PathUri,
        _: Vec<u8>,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn create_directory<'a>(
        &'a self,
        _: &'a PathUri,
        _: CreateDirectoryOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn get_metadata<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, FileMetadata> {
        unsupported()
    }

    fn read_directory<'a>(
        &'a self,
        _: &'a PathUri,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, Vec<ReadDirectoryEntry>> {
        unsupported()
    }

    fn remove<'a>(
        &'a self,
        _: &'a PathUri,
        _: RemoveOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }

    fn copy<'a>(
        &'a self,
        _: &'a PathUri,
        _: &'a PathUri,
        _: CopyOptions,
        _: Option<&'a FileSystemSandboxContext>,
    ) -> ExecutorFileSystemFuture<'a, ()> {
        unsupported()
    }
}

use anyhow::Context;
use anyhow::Result;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

const PUBLICATION_LOCK_FAILED: &str = "failed to lock schema publication root";

#[derive(Clone, Copy, Debug, Default)]
pub struct SchemaFixtureOptions {
    pub experimental_api: bool,
}

/// Regenerates schema fixtures with configurable options.
pub fn write_schema_fixtures_with_options(
    schema_root: &Path,
    prettier: Option<&Path>,
    options: SchemaFixtureOptions,
) -> Result<()> {
    std::fs::create_dir_all(schema_root)?;
    // Snapshot both destinations under the publication lock. Do not keep
    // other writers waiting on generation or an external formatter.
    let publication_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(schema_root.join(".schema-publication.lock"))?;
    publication_lock
        .lock()
        .context(PUBLICATION_LOCK_FAILED)?;
    let baseline = [
        ("typescript", fixture_snapshot(&schema_root.join("typescript"))?),
        ("json", fixture_snapshot(&schema_root.join("json"))?),
    ];
    publication_lock.unlock()?;

    let staging = tempfile::Builder::new()
        .prefix(".schema-staging-")
        .tempdir_in(schema_root)?;
    let typescript_out_dir = staging.path().join("typescript");
    let json_out_dir = staging.path().join("json");

    crate::export::generate_ts_in_fixture_stage(
        &typescript_out_dir,
        prettier,
        crate::GenerateTsOptions {
            experimental_api: options.experimental_api,
            ..crate::GenerateTsOptions::default()
        },
    )?;
    crate::generate_json_with_experimental(&json_out_dir, options.experimental_api)?;

    publication_lock
        .lock()
        .context(PUBLICATION_LOCK_FAILED)?;

    // Publish only after both generators (including the formatter) succeed.
    // Readers can observe the rename boundary, but successful writers cannot
    // interleave generations and failures restore already-published siblings.
    // An equivalent concurrent publication is already complete. A different
    // one invalidates this generation, including an absent-to-present change.
    let mut changed = Vec::new();
    for (label, expected) in baseline {
        let destination = schema_root.join(label);
        if same_fixture_tree(&staging.path().join(label), &destination).unwrap_or(false) {
            continue;
        }
        anyhow::ensure!(
            fixture_snapshot(&destination)? == expected,
            "schema destination changed during generation: {}",
            destination.display()
        );
        changed.push(label);
    }
    let mut published = Vec::new();
    for label in changed {
        let destination = schema_root.join(label);
        let previous = staging.path().join(format!("previous-{label}"));
        match publish_fixture_subtree(
            &staging.path().join(label),
            &destination,
            &previous,
            |from, to| std::fs::rename(from, to),
        ) {
            Ok(had_previous) => published.push((label, had_previous)),
            Err(error) => {
                let mut rollback_errors = Vec::new();
                for (previous_label, had_previous) in published.into_iter().rev() {
                    let destination = schema_root.join(previous_label);
                    let replacement = staging.path().join(previous_label);
                    let previous = staging.path().join(format!("previous-{previous_label}"));
                    if let Err(rollback_error) = std::fs::rename(&destination, &replacement)
                        .and_then(|()| {
                            // A relative symlink can stop resolving when moved
                            // into staging. Restore the entry we actually saved.
                            if had_previous {
                                std::fs::rename(&previous, &destination)
                            } else {
                                Ok(())
                            }
                        })
                    {
                        rollback_errors.push(format!("{previous_label}: {rollback_error}"));
                    }
                }
                // A failed Windows rename must not delete either the replacement
                // or an old subtree whose rollback was also blocked.
                let recovery = staging.keep();
                return Err(error).with_context(|| {
                    format!(
                        "schema publication failed; recovery data retained at {}; sibling rollback errors: {:?}",
                        recovery.display(), rollback_errors
                    )
                });
            }
        }
    }
    drop(publication_lock);
    Ok(())
}

#[derive(PartialEq)]
enum FixtureEntry {
    Directory,
    Link(PathBuf),
    File([u8; 32]),
}

// Preserve exact spelling and empty directories. Never follow a junction
// outside the output tree or confuse an unreadable entry with an absent one.
fn fixture_snapshot(root: &Path) -> io::Result<BTreeMap<PathBuf, FixtureEntry>> {
    let mut snapshot = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&relative)
        };
        let info = match fs::symlink_metadata(&path) {
            Ok(info) => info,
            Err(error) if relative.as_os_str().is_empty() && error.kind() == io::ErrorKind::NotFound => {
                return Ok(snapshot);
            }
            Err(error) => return Err(error),
        };
        #[cfg(windows)]
        let link = std::os::windows::fs::MetadataExt::file_attributes(&info) & 0x400 != 0;
        #[cfg(not(windows))]
        let link = info.is_symlink();
        let entry = if link {
            FixtureEntry::Link(fs::read_link(&path)?)
        } else if info.is_dir() {
            for child in fs::read_dir(&path)? {
                pending.push(relative.join(child?.file_name()));
            }
            FixtureEntry::Directory
        } else if info.is_file() {
            let mut file = fs::File::open(&path)?;
            let mut digest = Sha256::new();
            let mut buffer = [0; 8192];
            loop {
                let count = read_retrying_interrupted(&mut file, &mut buffer)?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
            }
            FixtureEntry::File(digest.finalize().into())
        } else {
            return Err(io::Error::other(format!("unsupported schema entry: {}", path.display())));
        };
        snapshot.insert(relative, entry);
    }
    Ok(snapshot)
}

fn same_fixture_tree(new: &Path, existing: &Path) -> io::Result<bool> {
    let new_info = fs::symlink_metadata(new)?;
    let old_info = fs::symlink_metadata(existing)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if old_info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(false);
        }
    }

    if new_info.is_dir() && old_info.is_dir() {
        let entries = |path: &Path| -> io::Result<_> {
            let mut entries = fs::read_dir(path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<_>>>()?;
            entries.sort_unstable();
            Ok(entries)
        };
        let names = entries(new)?;
        if names != entries(existing)? {
            return Ok(false);
        }
        for name in names {
            if !same_fixture_tree(&new.join(&name), &existing.join(name))? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if !new_info.is_file() || !old_info.is_file() || new_info.len() != old_info.len() {
        return Ok(false);
    }
    same_file_contents(&mut fs::File::open(new)?, &mut fs::File::open(existing)?)
}

fn same_file_contents(new: &mut fs::File, existing: &mut fs::File) -> io::Result<bool> {
    let mut new_block = [0; 8192];
    let mut old_block = [0; 8192];
    loop {
        let length = read_retrying_interrupted(new, &mut new_block)?;
        if length == 0 {
            return Ok(read_retrying_interrupted(existing, &mut old_block[..1])? == 0);
        }
        existing.read_exact(&mut old_block[..length])?;
        if new_block[..length] != old_block[..length] {
            return Ok(false);
        }
    }
}

fn read_retrying_interrupted(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

fn publish_fixture_subtree(
    source: &Path,
    destination: &Path,
    previous: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<bool> {
    let had_previous = match std::fs::symlink_metadata(destination) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect {}", destination.display()));
        }
    };
    if had_previous {
        rename(destination, previous)
            .with_context(|| format!("failed to preserve {}", destination.display()))?;
    }
    if let Err(error) = rename(source, destination) {
        if had_previous {
            rename(previous, destination).with_context(|| {
                format!(
                    "failed to restore {}; previous data remains at {}; publish error: {error}",
                    destination.display(),
                    previous.display()
                )
            })?;
        }
        return Err(error).with_context(|| format!("failed to publish {}", destination.display()));
    }
    Ok(had_previous)
}

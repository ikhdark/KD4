use anyhow::Context;
use anyhow::Result;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;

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

    // Each generation owns a staging tree. Serialize only publication and
    // rollback, using the same persistent lock file for all writers.
    let publication_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(schema_root.join(".schema-publication.lock"))?;
    publication_lock
        .lock()
        .context("failed to lock schema publication root")?;

    // Publish only after both generators (including the formatter) succeed.
    // Readers can observe the rename boundary, but successful writers cannot
    // interleave generations and failures restore already-published siblings.
    // Compare before the first rename. Unreadable entries still go through
    // normal replacement; filesystem type and spelling are part of equality.
    let changed = ["typescript", "json"]
        .into_iter()
        .filter(|label| {
            !same_fixture_tree(&staging.path().join(label), &schema_root.join(label))
                .unwrap_or(false)
        })
        .collect::<Vec<_>>();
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

use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::io;

/// Finds the nearest ancestor holding a project root marker. `None` means no
/// marker was found; callers fall back to `cwd` but must keep the distinction.
pub(super) async fn find_project_root(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root_markers: &[String],
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<AbsolutePathBuf>> {
    if project_root_markers.is_empty() {
        return Ok(None);
    }

    // Listed up front: a lazily mapped walk would hold a borrowing closure
    // across the probes below, and this future must stay `Send`.
    let mut candidates = Vec::new();
    for ancestor in cwd.ancestors() {
        for marker in project_root_markers {
            let marker_path = ancestor.join(marker);
            candidates.push((ancestor.clone(), marker_path));
        }
    }
    first_present_discovery_probe(fs, candidates, probes).await
}

// Marker probes in flight at once while walking toward the filesystem root.
// Unmeasured; kept small because probes past the eventual hit are discarded.
const MAX_CONCURRENT_DISCOVERY_PROBES: usize = 4;

/// Returns the owner of the first `(owner, probed path)` candidate whose path
/// exists. Results are consumed strictly in candidate order, so the nearest
/// hit and the first error win exactly as in a one-at-a-time walk; a probe
/// started past that point is dropped and its outcome never observed. The
/// first candidate is probed alone: it is the common hit and then costs one
/// metadata request, as before.
async fn first_present_discovery_probe(
    fs: &dyn ExecutorFileSystem,
    candidates: Vec<(AbsolutePathBuf, AbsolutePathBuf)>,
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<AbsolutePathBuf>> {
    use futures::StreamExt;

    let mut candidates = candidates.into_iter();
    let Some((owner, path)) = candidates.next() else {
        return Ok(None);
    };
    if cached_discovery_metadata(fs, &path, probes)
        .await?
        .is_some()
    {
        return Ok(Some(owner));
    }

    let mut in_flight = futures::stream::FuturesOrdered::new();
    loop {
        while in_flight.len() < MAX_CONCURRENT_DISCOVERY_PROBES {
            let Some((owner, path)) = candidates.next() else {
                break;
            };
            // Reuse is decided when the probe starts; it holds no borrow of
            // `probes` while in flight.
            let known = probes.get(&path).cloned();
            in_flight.push_back(async move {
                let metadata = match known {
                    Some(metadata) => Ok(metadata),
                    None => discovery_metadata(fs, &path).await,
                };
                (owner, path, metadata)
            });
        }
        let Some((owner, path, metadata)) = in_flight.next().await else {
            return Ok(None);
        };
        let metadata = metadata?;
        let present = metadata.is_some();
        // Keep the request-local reuse for every probe this walk did observe.
        probes.insert(path, metadata);
        if present {
            return Ok(Some(owner));
        }
    }
}

pub(super) async fn find_git_checkout_root(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<AbsolutePathBuf>> {
    let base = match cached_discovery_metadata(fs, cwd, probes).await? {
        Some(metadata) if metadata.is_directory => cwd.clone(),
        _ => match cwd.parent() {
            Some(parent) => parent,
            None => return Ok(None),
        },
    };

    let mut candidates = Vec::new();
    for dir in base.ancestors() {
        let dot_git = dir.join(".git");
        candidates.push((dir, dot_git));
    }
    first_present_discovery_probe(fs, candidates, probes).await
}

type DiscoveryProbes =
    std::collections::HashMap<AbsolutePathBuf, Option<codex_file_system::FileMetadata>>;

async fn cached_discovery_metadata(
    fs: &dyn ExecutorFileSystem,
    path: &AbsolutePathBuf,
    probes: &mut DiscoveryProbes,
) -> io::Result<Option<codex_file_system::FileMetadata>> {
    if let Some(metadata) = probes.get(path) {
        return Ok(metadata.clone());
    }
    let metadata = discovery_metadata(fs, path).await?;
    probes.insert(path.clone(), metadata.clone());
    Ok(metadata)
}

pub(super) async fn discovery_metadata(
    fs: &dyn ExecutorFileSystem,
    path: &AbsolutePathBuf,
) -> io::Result<Option<codex_file_system::FileMetadata>> {
    match fs.get_metadata(&PathUri::from_abs_path(path)).await {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(not_inspectable(path, err)),
    }
}

pub(super) fn not_inspectable(path: &AbsolutePathBuf, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!("Failed to inspect {}: {err}", path.display()),
    )
}

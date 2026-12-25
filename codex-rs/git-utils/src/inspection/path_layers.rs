use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::DiffInspection;
use super::repository_root;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command;
use crate::git_path::relative_git_path;
use crate::revision::resolve_read_revision;
use crate::operations::read::spawn_git_read;
use crate::operations::read::strip_git_line_ending;
use crate::revision::valid_oid;
use crate::operations::GitCommandControl;

const LAYER_TOO_LARGE: &str = "layer view exceeds the 4096-byte per-layer limit";
const UNMERGED_INDEX: &str = "unmerged index; inspect conflicts for separate stages";

const LAYER_BYTES: usize = 4096;
const LAYER_METADATA_BYTES: usize = 32 * 1024;

#[derive(Serialize)]
pub struct PathLayers {
    repository_root: PathBuf,
    path: String,
    commit_oid: String,
    committed: Option<BlobLayer>,
    index: Option<BlobLayer>,
    worktree: Option<LayerBytes>,
    observation_sha256: String,
    atomic_snapshot: bool,
}

#[derive(Serialize)]
struct BlobLayer {
    mode: String,
    oid: String,
    #[serde(flatten)]
    content: LayerBytes,
}

#[derive(Clone, Serialize)]
struct LayerBytes {
    bytes: usize,
    data_hex: String,
    sha256: String,
}

impl LayerBytes {
    fn new(data: Vec<u8>) -> Self {
        Self {
            bytes: data.len(),
            sha256: crate::working_tree::hex(Sha256::digest(&data)),
            data_hex: crate::working_tree::hex(data),
        }
    }
}

impl DiffInspection {
    pub async fn inspect_path_layers(
        cwd: PathBuf,
        path: String,
        expected: Option<String>,
    ) -> Result<PathLayers, String> {
        if expected.as_deref().is_some_and(|hash| !crate::historical::valid_sha256(hash)) {
            return Err("if_layer_sha256 must be a previous layer observation SHA-256".into());
        }
        if path.len() > 1024
            || path.contains(['\\', '<', '>', '"', '|', '?', '*'])
            || path.split('/').count() > 32
            || path.split('/').any(|component| {
                component.ends_with(['.', ' '])
                    || component.eq_ignore_ascii_case(".git")
                    || component.bytes().any(|byte| byte < 32)
            })
        {
            return Err("layer view requires one exact repository-relative path, not administrative or aliased paths".into());
        }
        let path = relative_git_path(&path)?;
        spawn_git_read(move |control| capture_path_layers(&cwd, &path, expected, control)).await
    }
}

fn capture_path_layers(
    cwd: &Path,
    path: &str,
    expected: Option<String>,
    control: &GitCommandControl,
) -> Result<PathLayers, String> {
    let repository_root = repository_root(cwd, control)?;
    let canonical_root = repository_root.canonicalize().map_err(|error| error.to_string())?;
    let admin_dirs = ["--absolute-git-dir", "--git-common-dir"]
        .map(|arg| {
            let value = read_git(
                &repository_root,
                &["rev-parse", "--path-format=absolute", arg],
                LAYER_METADATA_BYTES,
                control,
            )?;
            PathBuf::from(strip_git_line_ending(&value))
                .canonicalize()
                .map_err(|error| error.to_string())
        })
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    let commit_oid = resolve_read_revision(&repository_root, "HEAD", control)?;
    let index = || {
        read_git(
            &repository_root,
            &["--literal-pathspecs", "ls-files", "--stage", "-z", "--", path],
            LAYER_METADATA_BYTES,
            control,
        )
    };
    let staged = index()?;
    let tree = read_git(
        &repository_root,
        &["--literal-pathspecs", "ls-tree", "--full-tree", "-z", &commit_oid, "--", path],
        LAYER_METADATA_BYTES,
        control,
    )?;
    let blob = |listing: &str, committed: bool, previous: Option<&BlobLayer>| {
        let mut entry = None;
        for record in listing.split_terminator('\0') {
            let (header, name) = record.split_once('\t').ok_or("invalid exact layer Git entry")?;
            if name != path {
                return Err("layer view accepts an exact file, not a directory or path alias".into());
            }
            let fields = header.split(' ').collect::<Vec<_>>();
            let [mode, second, third] = fields.as_slice() else {
                return Err("invalid exact layer Git metadata".into());
            };
            let object = if committed {
                if *second != "blob" {
                    return Err("committed layer is not a regular Git blob".into());
                }
                third
            } else {
                if *third != "0" {
                    return Err(UNMERGED_INDEX.into());
                }
                second
            };
            if !matches!(*mode, "100644" | "100755") || !valid_oid(object) || entry.is_some() {
                return Err("layer view requires one regular Git blob".into());
            }
            let content = if let Some(layer) = previous.filter(|layer| layer.oid == *object) {
                // The validated Git object ID binds the same bytes; preserve
                // each layer's independent mode and wire representation.
                layer.content.clone()
            } else {
                let result = read_git_command(
                    &repository_root, &["cat-file", "blob", object], LAYER_BYTES + 1, control,
                )?;
                if !result.status.success() {
                    return Err("layer Git blob is unavailable".into());
                }
                if result.stdout.len() > LAYER_BYTES {
                    return Err(LAYER_TOO_LARGE.into());
                }
                LayerBytes::new(result.stdout)
            };
            entry = Some(BlobLayer {
                mode: (*mode).into(),
                oid: (*object).into(),
                content,
            });
        }
        Ok::<_, String>(entry)
    };
    let worktree = || {
        control.check().map_err(|error| error.to_string())?;
        capture_raw_layer(&canonical_root, path, &admin_dirs)
    };
    let committed = blob(&tree, true, None)?;
    let index_blob = blob(&staged, false, committed.as_ref())?;
    let raw = worktree()?;
    if index()? != staged
        || resolve_read_revision(&repository_root, "HEAD", control)? != commit_oid
        || worktree()? != raw
    {
        return Err("HEAD, exact index entry or raw worktree changed during layer capture".into());
    }
    // Compare both worktree observations as raw bytes before encoding once.
    let raw = raw.map(LayerBytes::new);
    let mut digest = Sha256::new();
    let mut field = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    field(b"git-path-layers-v1");
    field(canonical_root.as_os_str().as_encoded_bytes());
    field(path.as_bytes());
    field(commit_oid.as_bytes());
    field(tree.as_bytes());
    field(staged.as_bytes());
    field(raw.as_ref().map_or("", |value| value.sha256.as_str()).as_bytes());
    let observation_sha256 = crate::working_tree::hex(digest.finalize());
    if expected.is_some_and(|hash| !hash.eq_ignore_ascii_case(&observation_sha256)) {
        return Err("exact path layer observation changed since the requested identity".into());
    }
    Ok(PathLayers {
        repository_root,
        path: path.into(),
        commit_oid,
        committed,
        index: index_blob,
        worktree: raw,
        observation_sha256,
        atomic_snapshot: false,
    })
}

fn capture_raw_layer(
    root: &Path,
    path: &str,
    admin_dirs: &[PathBuf],
) -> Result<Option<Vec<u8>>, String> {
    use std::io::ErrorKind;
    let mut target = root.to_path_buf();
    let mut pieces = path.split('/').peekable();
    while let Some(part) = pieces.next() {
        target.push(part);
        if admin_dirs.iter().any(|dir| target.starts_with(dir)) {
            return Err("administrative Git paths are not worktree source".into());
        }
        if pieces.peek().is_some() {
            let canonical = match target.canonicalize() {
                Ok(value) => value,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            if canonical != target {
                return Err("layer view refuses case aliases or redirected directories".into());
            }
        }
    }
    let parent = target.parent().ok_or("invalid worktree path")?;
    let _parents = codex_file_system::lock_directory_chain(parent)
        .map_err(|error| error.to_string())?;
    // Check the nested-repository markers while ancestor directories are pinned.
    for directory in parent.ancestors().take_while(|directory| *directory != root) {
        match directory.join(".git").symlink_metadata() {
            Ok(_) => return Err("worktree path crosses a nested repository".into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let file = match codex_file_system::open_regular_file_no_follow(&target) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let resolved = codex_file_system::resolved_file_path(&file).map_err(|error| error.to_string())?;
    if resolved != target {
        return Err("layer view refuses a worktree path alias".into());
    }
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > LAYER_BYTES as u64 {
        return Err(LAYER_TOO_LARGE.into());
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    (&file).take(LAYER_BYTES as u64 + 1).read_to_end(&mut data)
        .map_err(|error| error.to_string())?;
    let after = file.metadata().map_err(|error| error.to_string())?;
    if data.len() != metadata.len() as usize
        || after.len() != metadata.len()
        || after.modified().map_err(|error| error.to_string())?
            != metadata.modified().map_err(|error| error.to_string())?
    {
        return Err("raw worktree source changed while being read".into());
    }
    Ok(Some(data))
}

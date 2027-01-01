//! Owns which files a checkout or a commit holds, and reading many files of one commit at once.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::git_path::repository_root;
use crate::operations::read::git_diagnostic;
use crate::operations::read::read_git;
use crate::operations::read::read_git_command_with_input;
use crate::operations::read::spawn_git_read;
use crate::revision::resolve_read_revision;
use crate::revision::valid_oid;

const LISTING_LIMIT: usize = 64 * 1024 * 1024;
const CONTENTS_LIMIT: usize = 64 * 1024 * 1024;
const INVALID_LISTING: &str = "invalid Git tree listing";
const INVALID_BATCH: &str = "invalid Git object batch";

/// Paths are relative to the root, with `/`, in Git's order.
pub struct CheckoutFiles {
    pub repository_root: PathBuf,
    pub paths: Vec<String>,
}

pub struct CommitFiles {
    pub repository_root: PathBuf,
    pub commit_oid: String,
    pub paths: Vec<String>,
    /// The bytes of the files that the caller wanted.
    pub contents: BTreeMap<String, Vec<u8>>,
}

/// The tracked files of the checkout around `cwd`, and with `untracked` also those Git does not
/// ignore. `patterns` are Git pathspecs; none means every file.
pub async fn checkout_files(cwd: PathBuf, patterns: Vec<String>, untracked: bool) -> Result<CheckoutFiles, String> {
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let mut args = vec!["ls-files", "-z", "--cached"];
        if untracked {
            args.extend(["--others", "--exclude-standard"]);
        }
        args.push("--");
        args.extend(patterns.iter().map(String::as_str));
        let listing = read_git(&root, &args, LISTING_LIMIT, control)?;
        let mut paths = listing.split_terminator('\0').map(str::to_owned).collect::<Vec<_>>();
        // An unmerged file is listed once per stage.
        paths.sort_unstable();
        paths.dedup();
        Ok(CheckoutFiles { repository_root: root, paths })
    })
    .await
}

/// The files of one commit, with the bytes of those that `wanted` accepts.
pub async fn commit_files(
    cwd: PathBuf,
    revision: String,
    wanted: impl Fn(&str) -> bool + Send + 'static,
) -> Result<CommitFiles, String> {
    spawn_git_read(move |control| {
        let root = repository_root(&cwd, control)?;
        let commit = resolve_read_revision(&root, &revision, control)?;
        let listing = read_git(&root, &["ls-tree", "-r", "-z", "--full-tree", &commit], LISTING_LIMIT, control)?;
        let (mut paths, mut chosen, mut request) = (Vec::new(), Vec::new(), String::new());
        for entry in listing.split_terminator('\0') {
            let (header, path) = entry.split_once('\t').ok_or(INVALID_LISTING)?;
            let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
            let [mode, "blob", oid] = fields[..] else { continue };
            if !valid_oid(oid) {
                return Err(INVALID_LISTING.into());
            }
            // Symlinks are blobs too, whose bytes are a path.
            if mode.starts_with("100") && wanted(path) {
                chosen.push(path.to_owned());
                request.push_str(oid);
                request.push('\n');
            }
            paths.push(path.to_owned());
        }
        let mut contents = BTreeMap::new();
        if !chosen.is_empty() {
            let output = read_git_command_with_input(
                &root, &["cat-file", "--batch"], None, &[], CONTENTS_LIMIT, control, Some(request.as_bytes()),
            )?;
            if !output.status.success() {
                return Err(format!("Git object batch failed: {}", git_diagnostic(&output.stderr)));
            }
            let mut rest = output.stdout.as_slice();
            for path in chosen {
                let (bytes, next) = batch_entry(rest).ok_or(INVALID_BATCH)?;
                contents.insert(path, bytes.to_vec());
                rest = next;
            }
        }
        Ok(CommitFiles { repository_root: root, commit_oid: commit, paths, contents })
    })
    .await
}

/// The bytes of the first object of a batch, and what follows it.
fn batch_entry(batch: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = batch.iter().position(|byte| *byte == b'\n')?;
    let header = std::str::from_utf8(&batch[..end]).ok()?;
    let size = header.rsplit_once(' ')?.1.parse::<usize>().ok()?;
    let (bytes, rest) = batch[end + 1..].split_at_checked(size)?;
    Some((bytes, rest.strip_prefix(b"\n")?))
}

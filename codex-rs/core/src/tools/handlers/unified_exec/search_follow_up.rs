//! Owns running the read-only search for what a finished ripgrep command left out.

use std::path::Path;
use std::time::Duration;

use codex_command_analysis::command_search::follow_up::FollowUp;
use codex_command_analysis::command_search::follow_up::LeftOut;
use tokio::io::AsyncReadExt;

const LIMIT: Duration = Duration::from_secs(2);
const SHOWN_BYTES: usize = 4 * 1024;
const READ_BYTES: u64 = 256 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The matches of the search, labelled. `None` if it did not end well in time: then nothing
/// is known about the part that was left out.
pub(super) async fn run(follow_up: &FollowUp, cwd: &Path) -> Option<String> {
    let searched = match &follow_up.left_out {
        LeftOut::Moved { requested, found } => format!(
            "`{requested}` does not exist; the same search in `{found}`, the only path found like it"
        ),
        LeftOut::Wildcard(path) => format!("rg does not expand `{path}`; the same search in the matching paths"),
        LeftOut::Hidden(directories) => format!(
            "rg skips hidden directories; the same search in {}",
            directories.iter().map(|path| format!("`{path}`")).collect::<Vec<_>>().join(", ")
        ),
    };
    let (code, output) = tokio::time::timeout(LIMIT, search(&follow_up.args, cwd, READ_BYTES)).await.ok()??;
    match code {
        0 => {
            let text = String::from_utf8_lossy(&output);
            let text = text.trim_end();
            if text.len() <= SHOWN_BYTES {
                return Some(format!("{searched}:\n{text}"));
            }
            let cut = &text[..text.floor_char_boundary(SHOWN_BYTES)];
            let shown = cut.rsplit_once('\n').map_or(cut, |(whole, _)| whole);
            Some(format!("{searched} (first {} lines; more follow):\n{shown}", shown.lines().count()))
        }
        1 => Some(format!("{searched}: no match.")),
        _ => None,
    }
}

/// The exit code and the output, up to `limit` bytes.
pub(in crate::tools::handlers) async fn search(args: &[String], cwd: &Path, limit: u64) -> Option<(i32, Vec<u8>)> {
    // The bundled program only: a PATH lookup could find one that the repository supplies.
    let (program, _lease) = crate::tools::handlers::file_search::FileSearchHandler::bundled_rg().ok()?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("RIPGREP_CONFIG_PATH")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut output = Vec::new();
    child.stdout.take()?.take(limit).read_to_end(&mut output).await.ok()?;
    if output.len() as u64 == limit {
        // Enough to show. Dropping the child ends it.
        return Some((0, output));
    }
    Some((child.wait().await.ok()?.code()?, output))
}

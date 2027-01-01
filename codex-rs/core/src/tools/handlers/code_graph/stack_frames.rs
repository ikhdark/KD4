//! Owns naming the code behind the stack traces of a failed command.

use std::path::PathBuf;
use std::time::Duration;

use codex_code_graph::index::index_for;
use codex_code_graph::queries::runs::failures;

use super::on_worker;

/// The result waits for this. An index that is not ready by then is kept for the next failure.
const TIME: Duration = Duration::from_secs(1);
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_TRACES: usize = 2;
const MAX_FRAMES: usize = 5;
const TRACE_MARKS: [&str; 3] = ["\n    at ", "Traceback (most recent call last)", "panicked at "];

/// One line for each frame in this checkout: its place, the symbol around it and the source line.
/// None without a trace, without such a frame, or when the answer would be late.
pub(crate) async fn stack_frames(output: &[u8], cwd: PathBuf) -> Option<String> {
    let text = String::from_utf8_lossy(&output[output.len().saturating_sub(MAX_OUTPUT_BYTES)..]).into_owned();
    if !TRACE_MARKS.iter().any(|mark| text.contains(mark)) {
        return None;
    }
    let root = codex_git_utils::get_git_repo_root(&cwd)?;
    let root = dunce::canonicalize(&root).unwrap_or(root);
    let found = on_worker(move |cancelled| {
        let index = index_for(&root);
        let snapshot = index.refresh(cancelled).ok()?;
        Some(failures(&index, &snapshot.graph, &text))
    });
    let found = tokio::time::timeout(TIME, found).await.ok()?.ok()??;
    let rows = found.iter().take(MAX_TRACES).flat_map(|failure| failure.frames.iter().take(MAX_FRAMES)).map(|frame| {
        let symbol = frame.symbol.as_ref().map(|symbol| format!(" in {symbol}")).unwrap_or_default();
        format!("- {}{symbol}: {}", frame.at, frame.code.trim())
    }).collect::<Vec<_>>();
    (!rows.is_empty()).then(|| format!("Frames in this checkout, innermost first:\n{}", rows.join("\n")))
}
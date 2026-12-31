//! Host side of `codex_verification::runs`: tells the root session about every command of its
//! agents, how it ended and what used it, and asks which changed files have really run.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use codex_command_analysis::launch::cargo_packages;
use codex_command_analysis::run_blocking_command_analysis;
use codex_shell_command::launch::FoundCommand;
use codex_verification::rerun::Repeated;
use codex_verification::runs::Edit;
use codex_verification::runs::End;
use codex_verification::runs::Judgement;
use codex_verification::runs::NotRun;
use codex_verification::runs::Packages;
use codex_verification::runs::Runs;
use codex_verification::runs::Surroundings;
use codex_verification::runs::Visit;

use crate::session::session::Session;

/// The start and the end of a long output. Cargo names its program first, a crash comes last.
const OUTPUT_PART: usize = 128 * 1024;
/// A client may start and stop its own server inside one command.
const FIRST_LOOK: Duration = Duration::from_millis(25);
const LATER_LOOK: Duration = Duration::from_millis(200);

/// A worker can run what the root agent changed, and the other way round.
async fn runs(session: &Session) -> Arc<Runs> {
    let root = session.services.agent_control.root_session_for_permissions(session.thread_id).await;
    let services = &root.as_deref().unwrap_or(session).services;
    services.session_extension_data.get_or_init(Runs::default)
}

/// Agents number their calls independently.
fn key(session: &Session, call_id: &str) -> String {
    format!("{}/{call_id}", session.thread_id)
}

/// Its functions read files.
async fn with_runs<T: Default + Send + 'static>(
    session: &Session,
    work: impl FnOnce(&Runs) -> T + Send + 'static,
) -> T {
    let runs = runs(session).await;
    run_blocking_command_analysis(move || work(&runs)).await.unwrap_or_default()
}

fn end(exit_code: Option<i32>, expected: i32) -> End {
    match exit_code {
        Some(code) if code == expected => End::Passed,
        Some(code) => End::Failed(code),
        None => End::Stopped,
    }
}

fn text(output: &[u8]) -> String {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match output.len().checked_sub(2 * OUTPUT_PART) {
        Some(_) => text(&output[..OUTPUT_PART]) + &text(&output[output.len() - OUTPUT_PART..]),
        None => text(output),
    }
}

/// Register before spawning so even a very short command has an owner.
pub(crate) async fn launching(
    session: &Session,
    call_id: &str,
    environment: &HashMap<String, String>,
    edited: Vec<PathBuf>,
) {
    let call = key(session, call_id);
    let around = Surroundings {
        environment: environment.clone(),
        edited,
        packages: |command: &FoundCommand, cwd: &Path, environment| {
            let inputs = cargo_packages(command, cwd, environment)?;
            Some(Packages { packages: inputs.packages, directories: inputs.directories })
        },
    };
    with_runs(session, move |runs| runs.launched(call, around)).await;
}

/// Coalesce notifications without reading files on Windows' shared job thread.
/// Neither the notification nor this task owns the session or its processes.
pub(crate) async fn watch(session: &Session, call_id: &str, programs: Arc<codex_utils_pty::JobPrograms>) {
    let runs = runs(session).await;
    let call = key(session, call_id);
    let (signal, mut changes) = tokio::sync::mpsc::channel(1);
    programs.on_change(move || { let _ = signal.try_send(()); });
    runs.watch(&call, Arc::new(move || programs.all()));
    let owner = Arc::downgrade(&runs);
    tokio::spawn(async move {
        let start = tokio::time::Instant::now();
        loop {
            let Some(runs) = owner.upgrade() else { break };
            let id = call.clone();
            let Ok(looking) = run_blocking_command_analysis(move || runs.refresh(&id)).await else { break };
            let delay = if start.elapsed() < Duration::from_secs(2) { FIRST_LOOK } else { LATER_LOOK };
            tokio::select! {
                change = changes.recv() => if change.is_none() { break },
                () = tokio::time::sleep(delay), if looking => {}
            }
        }
    });
}

pub(crate) async fn not_started(session: &Session, call_id: &str) {
    runs(session).await.abandoned(&key(session, call_id));
}

/// The caller got this output while the command runs on.
pub(crate) async fn printed(session: &Session, call_id: &str, output: &[u8]) {
    if !output.is_empty() {
        runs(session).await.printed(&key(session, call_id), &text(output));
    }
}

/// `exit_code` is absent for a command that was stopped. A verification case can state another
/// exit code than zero as its right result. `changed` are the files that the command names and
/// has changed.
pub(crate) async fn ended(
    session: &Session,
    call_id: &str,
    command: &[String],
    exit_code: Option<i32>,
    expected: Option<i32>,
    output: &[u8],
    changed: Vec<PathBuf>,
) {
    let (call, command, output) = (key(session, call_id), command.join(" "), text(output));
    let end = end(exit_code, expected.unwrap_or_default());
    with_runs(session, move |runs| runs.ended(&call, &command, end, expected.unwrap_or_default(), &output, changed)).await;
}

/// The model sent input to the program of this call and saw what it did with it.
pub(crate) async fn received_input(session: &Session, call_id: &str) {
    runs(session).await.received_input(&key(session, call_id));
}

/// A tool outside KD4 answered. A browser or a request can have used a program that runs.
pub(crate) async fn used_by_tool(session: &Session, name: &str, arguments: &str, content: &[serde_json::Value]) {
    if let Some(visit) = Visit::by_tool(name, arguments) {
        let output = content.iter().filter_map(|item| item.get("text")?.as_str()).collect::<Vec<_>>().join("\n");
        with_runs(session, move |runs| runs.visited(&visit, &output)).await;
    }
}

/// KD4 ran these programs again itself, after they were rebuilt.
pub(crate) async fn repeated(session: &Session, started: std::time::SystemTime, repeats: Vec<Repeated>) {
    with_runs(session, move |runs| {
        for Repeated { program, text, exit_code } in repeats {
            runs.repeated(started, &program, text, end(exit_code, 0));
        }
    })
    .await;
}

pub(crate) async fn judge(session: &Session, edits: Vec<Edit>) -> Judgement {
    let runs = runs(session).await;
    let inputs = edits.clone();
    run_blocking_command_analysis(move || runs.judge(inputs)).await.unwrap_or_else(|_| Judgement {
        not_run: edits.into_iter().map(|edit| NotRun { edit, nearest: None }).collect(),
        ..Judgement::default()
    })
}

/// The newest command that ran code of a project and passed.
pub(crate) async fn last_passed(session: &Session) -> Option<String> {
    with_runs(session, Runs::last_passed).await
}

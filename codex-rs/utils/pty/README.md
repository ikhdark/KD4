# codex-utils-pty

Helpers for spawning processes under a PTY (ConPTY on Windows) or regular pipes behind one
session handle for stdin, output, resize, signals, and termination. Windows roots run inside a
Job Object so termination covers the process tree, while a normal root exit preserves
background descendants.

## API surface

- `spawn_pty_process(program, args, cwd, env, arg0, size)` → `SpawnedProcess`
- `spawn_pipe_process(program, args, cwd, env, arg0)` → `SpawnedProcess`
- `spawn_pipe_process_no_stdin(program, args, cwd, env, arg0)` → `SpawnedProcess` (stdin reads EOF)
- `spawn_from_driver(ProcessDriver)` → `SpawnedProcess` for integrations with their own process
  transport
- `SpawnedProcess` bundles `session`, split `stdout_rx`/`stderr_rx`, and `exit_rx` (oneshot exit
  code). Native split receivers preserve per-stream order; a PTY merges both
  streams into `stdout_rx`. Exact driver output requires `Lossless` input and
  complete capture.
- `combine_output_receivers(stdout_rx, stderr_rx)` → lossy `broadcast::Receiver<Vec<u8>>`. Slow
  consumers can lag and lose chunks, so use the split receivers for exact output.
- `ProcessHandle` exposes:
  - `writer_sender()` → byte-budgeted `StdinSender`; `close_stdin()` requests pipe closure and drops the owner's sender
  - `close_stdin_ordered().await` idempotently acknowledges physical pipe closure after queued input.
    Later writes fail. PTYs return Unsupported without injecting Ctrl-D/VEOF. Native pipe sender
    clones cannot keep stdin open. A driver needs a backend-provided close receipt to prove
    physical EOF; release the driver's sender clones before awaiting that receipt.
  - `resize(TerminalSize)` and `signal(ProcessSignal)`
  - `has_exited()` and `exit_code()`
  - `request_terminate()` cancels the Windows Job or Unix initial process group and leaves readers draining.
    Windows success requires job accounting to reach zero active processes; a native error or
    five-second confirmation deadline retains the terminator for retry, even after root exit.
    The wait blocks the calling thread, so async callers run `request_terminate()`/`terminate()`
    on the blocking pool; dropping a live handle on a multi-thread runtime worker uses `block_in_place`.
  - `finish()` releases an exited child without signalling it; `terminate()` does both
  - `release_pty_after_exit()` closes stdin and releases the pseudoconsole
  - `deferred_priority_class()` → the Windows priority class a lowered root must restore (below)
- `pipe::spawn_process_no_stdin_lowered_until_handoff(program, args, cwd, env, arg0)` →
  `(SpawnedProcess, pid, ObservedProcess)`: a NUL-stdin root that Windows creates like any other,
  then lowered to below normal while still suspended. It records the class Windows assigned
  (parent, Job and image-execution policy included) in `deferred_priority_class()` for the child to
  restore before it runs caller code. The pid and start observation let the launcher verify its
  hand-off client and attribute the root to the consuming call
  (`ObservedProcess::adopt_into_current_scope`). Used by core's speculative PowerShell launch.
- `conpty_supported()` → `bool` (Windows build check; always true elsewhere)
- `ManagedRootProcess` and `install_managed_root_admission_reclaimer` bound the number of live
  managed process trees.

## Output lifecycle

Output can arrive after the exit notification, so drain the split receivers until they close.
Pipe output closes once every holder of the child's pipe handles exits. ConPTY keeps its output
pipe open until the pseudoconsole is released, so the PTY waiter releases it when the root exits;
the reader then delivers the final frame and closes. `finish()` aborts pipe readers
unless the native process tree is known empty: descendants can otherwise hold inherited
handles indefinitely. When the tree is known empty, pipe readers can drain to EOF under
the same two-second cutoff as native PTY readers. `output_capture()` records native EOF separately from forced reader shutdown;
receiver closure alone does not certify complete capture.

Failed cancellation also keeps diagnostic readers and control handles through `finish()`.
Dropping an uncertain session transfers its terminator to reconciliation rather than releasing
its last job/admission handle. Normal root exit still permits intentional background descendants;
explicit cancellation of a retained job overrides that preservation.

Unix `signal(Interrupt)` uses the PTY foreground group on Linux; platforms without an
identity-safe terminal signal operation report Unsupported. Pipe interrupts retain group semantics.
Terminal input cannot provide a reliable pipe-like half-close: terminal state may change and
VEOF may be interpreted as data or a signal. Use pipe stdin when an EOF guarantee is required.

## Usage example

```rust
use std::collections::HashMap;
use std::path::Path;

use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;
use codex_utils_pty::spawn_pty_process;

async fn run() -> anyhow::Result<(Vec<u8>, i32)> {
    let env: HashMap<String, String> = std::env::vars().collect();
    let SpawnedProcess {
        session,
        mut stdout_rx,
        exit_rx,
        ..
    } = spawn_pty_process(
        "cmd.exe",
        &["/D".into(), "/C".into(), "echo hello".into()],
        Path::new("."),
        &env,
        &None,
        TerminalSize::default(),
    )
    .await?;

    let capture = session.output_capture();
    // The PTY merges stderr into stdout. Drain, then check the producer's EOF receipt.
    let mut output = Vec::new();
    while let Some(chunk) = stdout_rx.recv().await {
        output.extend_from_slice(&chunk);
    }
    let exit_code = exit_rx.await?;
    anyhow::ensure!(capture.complete(), "process output capture incomplete");
    drop(session);
    Ok((output, exit_code))
}
```

For a non-TTY subprocess, `spawn_pipe_process` omits the terminal-size argument
and returns separate stdout and stderr receivers. Drain both concurrently and
retain their bytes: dropping or ignoring stderr loses output, and leaving its
bounded queue undrained can stall the child. Close pipe stdin when input is done
if the child needs EOF before exiting, then check the capture receipt after draining.

The usage example above is documentation, not an executable test; see the
[repository test policy](../../../.codex/README.md#current-repository-state).

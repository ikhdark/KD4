//! Command dispatch, collection, and the separate wait tool.

const NESTED_COMMANDS: &str = concat!(
    r#"Routine commands: `const done = await run_command({program:"git",args:["status","--short"]}); text(done)` launches once and collects noninteractive work. "#,
    "Use `program`/`args` for literal arguments and `cmd` for shell syntax or builtins.",
);
const COMMAND_RESULTS: &str = concat!(
    "- Require successful completion before dependent work. Check done.ok and terminal outcome. ",
    "Unexpected exits reject with error.evidence. Use done.output for display, done.stdout and done.stderr for exact data only when done.streams_complete is true.\n",
    "- For independent programs use `await run_commands([{program,args}, ...])` (1–4) instead of a shell chain that can mask failures. ",
    "Inspect each ordered allSettled row: value is a run_command result; on rejection keep reason.evidence and reason.tool_failure. Never repeat successful siblings.\n",
);
const NO_NESTED_COMMANDS: &str = "No native `exec_command` is registered.";

pub(super) fn guidance(has_nested_exec_command: bool) -> (&'static str, &'static str) {
    if has_nested_exec_command {
        (
            NESTED_COMMANDS,
            COMMAND_RESULTS,
        )
    } else {
        (
            NO_NESTED_COMMANDS,
            "",
        )
    }
}

pub(super) const COLLECTION: &str = concat!(
    "- For a long build or run with other work left to do, launch it with `const r = await tools.exec_command({...args, yield_time_ms:1000}); store(\"build\", r)`, end the cell and go on. ",
    "Its result normally arrives by itself with a later tool result: do not poll it, start it again or edit files it reads. ",
    "Use `await await_command(load(\"build\"))` only when nothing else can proceed without it.\n",
    "- For interactive input, readiness, broad rg or inspecting failure, use `const r = await tools.exec_command(args)`. ",
    "It waits but returns nonzero exits as receipts (r.output, r.exit_code); r.session_id can mean running or unread output. ",
    "Collect with `await await_command(r)` before treating it as final; when a nonzero exit is an answer, pass {expected_exit_code: 1 or [0,1]} as second argument to it or run_command. ",
    "If collection hits a limit and error.evidence.terminal still has an owned polling handle, resume with await_command(error.evidence.terminal); keep error.evidence.observations. Limits, result fields and stdin: `/workflows/processes`. ",
    "For a dev server or fixture that several cells use: `await keep_server(name, execArgs, {ready:[\"text it prints when up\"], inputs:[...files it reads only at start]})`; it reuses the running one while nothing changed.\n",
    "- To choose between designs by evidence, `await compare_designs({name: async root => {...}}, {prepare, measure, read})` tries each on its own copy of the current checkout. Contract: `/workflows/processes/compare_designs`.",
);

pub(super) const WAIT: &str = concat!(
    "Use it only after `exec` reported `",
    script_running!(),
    " ...`, and repeat until it returns the terminal result. New input or an agent message ends a wait without stopping the cell.",
);

pub(crate) const FINISH_STDIN: &str = concat!(
    "For one text input and EOF: `const launch=await tools.exec_command({program,args,pipe_stdin:true})` (non-TTY; defaults to a short input handoff). ",
    "Only on an owned running pipe with stdin and close_stdin, use `const {collection}=await finish_stdin(launch,chars)`. ",
    "Sends once (empty means EOF only), closes the same pipe and returns {sent,eof,collection,terminal} with prior observations in collection. ",
    "Keep error.evidence (failure.terminal on unexpected exit); never resend, reclose or relaunch on uncertainty. ",
    "Use manage_process/interact for multiple inputs.",
);
const KEEP_SERVER: &str = concat!(
    "await keep_server(name, execArgs, {ready, inputs, timeout_ms?}) keeps one noninteractive server per name for the session. ",
    "It returns {reused:true,server} while the process runs, execArgs are the same and the content of every inputs file is the same; edits to other files never restart it, so list each config, env or lock file the server reads only at start, and pass [] only when there are none. ",
    "Otherwise it stops the earlier server, confirms that, starts a new one and returns {reused:false,reason,changed_inputs?,server,launch}. ",
    "ready holds literal texts of which one must be printed (up to timeout_ms, 1000–240000, default 60000). A wait that ends early keeps the server; call again with the same arguments. Ready text is not proof that a page or API works: check that yourself. ",
    "Reuse one folder and one port for the same source instead of copying it for each check. Stop it with tools.manage_process({operation:'interact', arguments:{...r.server, terminate:true}}).",
);
const RUN_COMMANDS: &str = concat!(
    "await run_commands(steps) runs 1–4 independent noninteractive programs concurrently, once per step. ",
    "Each step takes exec_command fields (program, optional args, no cmd or script_body) plus optional expected_exit_code and recover_streams. ",
    "Returns Promise.allSettled rows in input order. Check each value.ok and terminal outcome; a fulfilled probe need not be successful. ",
    "A rejected row retains the original reason, including any evidence and live handles. Never retry the batch. ",
    "Keep dependent steps separate and check the prerequisite before launching the next.",
);
const ISOLATE_FAILURE: &str = concat!(
    "await isolate_failure(call_id?, {max_runs?}) finds whose change breaks a build, check or test that failed in this session and passed before, in any session of this checkout. ",
    "The check_history notice after such a failure names the call. Without call_id it takes the newest failure. ",
    "It runs the same command in a private copy of the checkout, never in the checkout itself: first on the files that passed, then with your changes alone, then with fewer of them, for up to max_runs runs (default 6, at most 12). ",
    "Returns {verdict,files,runs,copy}. verdict yours: files are the fewest of your changed files found to cause the same failure. ",
    "others: your changes pass without the rest, so files are those that another session, a command or an editor changed last; copy then holds your changes on the files that passed: until the next call you can run other checks there, but do not edit there. ",
    "together: your changes fail only in combination with the others. ",
    "not_in_files: the check also fails on the files that passed, so the cause is the environment, a tool or an ignored file. ",
    "unclear: the copy cannot show it; reason says why. ",
    "runs holds the result of each run with its call_id. Builds there use their own folder: the first one starts from scratch, later ones continue from it. ",
    "Installed Node packages are links to those of the checkout; other ignored files are missing there. ",
    "One call at a time can use the copy, and each replaces its files.",
);
const RESTORE_LAST_PASS: &str = concat!(
    "await restore_last_pass(call_id?) undoes your own edits since the check last passed, as one guarded patch: changed files get their exact earlier bytes, files you added are removed, files you removed come back. ",
    "A file that anyone else also changed, or whose exact earlier bytes are unknown, stays as it is and is listed in kept with the reason. ",
    "Returns {patch,restored,kept,reason?}; patch is null if there was nothing to restore. Check patch.success. ",
    "Use it to give up an approach, not to find a cause: isolate_failure does that without touching your files.",
);
const COMPARE_DESIGNS: &str = concat!(
    "await compare_designs({name: async root => {...}, ...}, {prepare?, measure?, read?, runs = 5, keep = false}) tries 1–6 designs under equal conditions. ",
    "It copies the checkout as it is now, uncommitted files included, once per design and once unchanged as `current`, so edits by others meanwhile do not distort the result. ",
    "Each function edits only its own copy below the absolute path root, with the ordinary patch helpers or commands. ",
    "prepare, such as a build, runs once in each copy; measure runs `runs` times (1–20) in each, in rotating order. Both take run_command arguments, with workdir relative to the session cwd as usual. ",
    "read(done) turns one run_command result of measure into a finite number or named numbers. elapsed_ms, from launch to collected result, is always added; for short work let the program print its own time. ",
    "Returns {base,head,runs,designs:[{name,status,changes,prepare_ms?,metrics?:{[name]:{values,median,min,max,of_current,separated}},error?}],left_behind?}. ",
    "status is measured, prepared, edit_failed, prepare_failed or measure_failed; a design that fails does not stop the others. ",
    "of_current is the ratio of the medians. separated means that no run overlaps those of current; by chance alone that happens in 1 of 10 comparisons with 3 runs and 1 of 126 with 5. ",
    "Files that Git ignores, such as node_modules and build output, are not copied: let prepare create them, each copy in a build directory of its own. Let measure exit nonzero when the result is wrong, so that a design cannot win by being incorrect. ",
    "The copies are removed at the end unless keep is true; then entries have root, and git worktree remove --force removes them. A cancelled cell cannot remove its copies: git worktree list shows them as design-*. To adopt a design, make its edits in the checkout, which nothing here changes.",
);
const COMMAND_BOUNDARY: &str = concat!(
    "For long noninteractive work await_command retains the same live handle and accumulated observations across wait windows; no custom poll loop. ",
    "Silence is live progress metadata in session_capabilities.observation, not output or a request to restart. ",
    "Wait and stall limits do not terminate commands. ",
    "For an authorized hard limit, set runtime_timeout_ms on launch; inspect error and shutdown for confirmation, not exit code 124. ",
    "Resume the owned handle; readiness and exit observation are not collected success. ",
    "Collection requests the same owner's exact UTF-8 streams on resumption or a known gap if the observed bytes still fit. ",
    "run_command skips this automatic request for quiet_on_success or artifact_only_on_success launches. ",
    "quiet_on_success:true reduces only the display; quiet_success:true keeps recovery and any exact streams. ",
    "artifact_only_on_success:true separately requests omission of inline streams. ",
    "Check streams_complete. ",
    "To require exact streams after a bounded stop use await_command(error.evidence.terminal, {recover_streams:true}); false keeps ordinary deltas. ",
    "A retired owner may return exact streams from its command ledger without a fresh execution. ",
    "On indexed logs, append :stdout or :stderr to raw_output_artifact_id for read_tool_output; legacy mixed logs cannot separate streams.",
);

pub(super) fn processes() -> serde_json::Value {
    serde_json::json!({
        "helpers": ["run_command", "run_commands", "await_command", "finish_stdin", "keep_server", "isolate_failure", "restore_last_pass", "compare_designs"],
        "run_commands": RUN_COMMANDS,
        "finish_stdin": FINISH_STDIN,
        "keep_server": KEEP_SERVER,
        "isolate_failure": ISOLATE_FAILURE,
        "restore_last_pass": RESTORE_LAST_PASS,
        "compare_designs": COMPARE_DESIGNS,
        "launch": "exec_command returns nonzero exits as receipts, which the host reports even when unprinted; dispatch or deadline errors can reject. success is optional: do not require success === true, but an explicit false is not success. To accept parsed output as a successful result require exit_code === 0 and complete expected records; streams_complete authenticates neither. retained_output, when present, is the whole transcript, not another delta. session_id can remain after process exit while output is unread; readiness, status and grouped waits do not collect output. For one manual observation use tools.manage_process({operation:'interact', arguments:{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, chars:''}}).",
        "run_command": concat!(
            "await run_command(execArgs, options?) launches one noninteractive command (no pipe_stdin or tty) and collects it; options are those of await_command. await await_command(r, {expected_exit_code?, recover_streams?}) collects a receipt from exec_command or manage_process. Pass r unchanged, not a reconstruction. A finished command returns at once. ",
            "Both return {terminal,observations,exit_code,ok,success,output}, with stdout, stderr and streams_complete when exact. Unattended non-TTY commands with closed input continue across 300-second windows for up to 1 hour, or until 20 minutes pass without output; other commands get 300 seconds. ",
            "4 MiB bounds the evidence, not the display. output is the whole transcript when terminal.retained_output_complete is true, otherwise the observed display text; output_reduced:true means a part of it was reduced, so never parse it as JSON or JSONL."
        ),
        "outcomes": concat!(
            "ok requires a clean drained zero exit; success mirrors the terminal outcome when known. Collection also settles a native no-match, a direct comparison reporting differences_found and a confirmed shutdown. Partial paths and formatting failures are not passes; use the terminal outcome to establish task success. ",
            "expected_exit_code, one code or up to 16, collects a matching drained terminal receipt instead of rejecting, so a probe does not sink its Promise.all; the native exit code and failure status are unchanged. ",
            "After closing stdin, use the final .terminal receipt from collecting that close result, not an earlier live receipt. A collection limit is not process failure."
        ),
        "collection": "Collection stops after 256 observations. That does not stop the process: inspect error.evidence for the current handle.",
        "native": {"exec_command": ["arguments", "piped_input", "separate_streams", "output_custody"],
            "manage_process": ["stdin_acknowledgement", "pipe_eof", "event_filter", "event_result",
                "status_only", "status_result", "shutdown", "separate_streams"],
            "inspect_files": ["list"]},
        "native_operations": {"manage_process": ["interact", "wait"], "inspect_files": ["list"]},
        "boundary": COMMAND_BOUNDARY
    })
}

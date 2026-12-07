//! KDA evidence for the existing native validation inventory. This owner
//! never starts a scan: it binds an ordinary exec result and asks KDA to assess
//! its current inputs when the plan owner needs to make a decision.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use codex_protocol::models::PermissionProfile;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ExecCompilationProof;
use crate::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::command_output_artifact as artifacts;
use crate::unified_exec::ProcessOutputSnapshot;

const KIND: &str = "native_kda_scan_v1";
const ASSESS_BUDGET: Duration = Duration::from_secs(20);
const MAX_REPORT: usize = 64 * 1024 * 1024;
const MAX_ASSESS_OUTPUT: usize = 64 * 1024;

pub(crate) struct Admission {
    argv: Vec<String>,
    root: PathBuf,
    program: PathBuf,
    program_sha256: String,
    environment_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Receipt {
    kind: String,
    pub(crate) argv: Vec<String>,
    call_id: String,
    root: PathBuf,
    program: PathBuf,
    program_sha256: String,
    environment_sha256: String,
    status_path: PathBuf,
    report_sha256: String,
    gate_status: Verdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    architecture_closure_states: Vec<ArchitectureClosureState>,
}

#[derive(Deserialize, Serialize)]
struct ArchitectureClosureState {
    cause: String,
    execution: String,
    evidence: String,
    enforcement: String,
    count: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Pass,
    Deny,
}

impl Verdict {
    fn exit(self) -> i32 {
        match self {
            Self::Pass => 0,
            Self::Deny => 1,
        }
    }
}

fn eligible(turn: &TurnContext) -> bool {
    cfg!(windows)
        && turn
            .config
            .features
            .enabled(codex_features::Feature::Kd4Runtime)
        && matches!(turn.permission_profile(), PermissionProfile::Disabled)
        && turn.environments.single_local_environment().is_some()
}

fn safe_argv(argv: &[String]) -> bool {
    let [program, scan, rest @ ..] = argv else {
        return false;
    };
    if scan != "scan" || !Path::new(program).is_absolute() {
        return false;
    }
    // The default scan is Safe and covers every configured profile. Only
    // presentation and resource options can vary in this supported receipt.
    let mut seen = std::collections::BTreeSet::new();
    let mut args = rest.iter();
    while let Some(flag) = args.next() {
        if !seen.insert(flag) {
            return false;
        }
        match flag.as_str() {
            "--all-profiles" | "--no-workspace-exec" => {}
            "--jobs" | "--deadline-ms"
                if args
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .is_some_and(|n| n > 0) => {}
            "--progress" if args.next().is_some_and(|v| v == "never") => {}
            _ => return false,
        }
    }
    true
}

/// Preserve only what the installed, read-only assessor needs. Reject
/// discretionary Cargo/Rust overrides (including credentials and alternate
/// executables) rather than passing them to an automatic subprocess.
fn probe_env(env: &HashMap<String, String>) -> Option<HashMap<String, String>> {
    let mut selected = HashMap::new();
    for (name, value) in env {
        let key = name.to_ascii_uppercase();
        let allowed = matches!(
            key.as_str(),
            "CARGO_HOME"
                | "CARGO_NET_OFFLINE"
                | "CARGO_TARGET_DIR"
                | "RUSTUP_HOME"
                | "RUSTUP_TOOLCHAIN"
                | "RUSTUP_AUTO_INSTALL"
                | "PATH"
                | "PATHEXT"
                | "HOME"
                | "USERPROFILE"
                | "LOCALAPPDATA"
                | "APPDATA"
                | "SYSTEMROOT"
                | "WINDIR"
                | "SYSTEMDRIVE"
                | "TEMP"
                | "TMP"
                | "PROGRAMFILES"
                | "PROGRAMFILES(X86)"
                | "PROCESSOR_ARCHITECTURE"
                | "NODEFAULTCURRENTDIRECTORYINEXEPATH"
        );
        if !allowed && (key.starts_with("CARGO") || key.starts_with("RUST")) {
            return None;
        }
        if allowed && selected.insert(key, value.clone()).is_some() {
            return None;
        }
    }
    let paths = std::env::split_paths(selected.get("PATH")?).collect::<Vec<_>>();
    if paths.is_empty() || paths.iter().any(|p| !p.is_absolute()) {
        return None;
    }
    // The same bound values go to scan_assess. Its own filesystem, Cargo and
    // toolchain identity checks remain authoritative.
    Some(selected)
}

fn env_digest(env: &HashMap<String, String>) -> String {
    let entries: BTreeMap<_, _> = env.iter().collect();
    let bytes = serde_json::to_vec(&entries).expect("environment strings are serializable");
    hex::encode(Sha256::digest(bytes))
}

fn installed_analyzer(env: &HashMap<String, String>) -> Option<PathBuf> {
    let home = env
        .get("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env.get("USERPROFILE").map(|p| Path::new(p).join(".cargo")))?;
    if !home.is_absolute() {
        return None;
    }
    let home = home.canonicalize().ok()?;
    let exe = home.join("bin/cargo-kda.exe").canonicalize().ok()?;
    (exe.starts_with(&home) && exe.is_file()).then_some(exe)
}

async fn digest_program(path: &Path) -> Option<String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        if size == 0 || size > 512 * 1024 * 1024 {
            return None;
        }
        let mut hasher = Sha256::new();
        use std::io::Read;
        let mut reader = file.by_ref().take(size + 1);
        let mut consumed = 0u64;
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = reader.read(&mut buffer).ok()?;
            if count == 0 {
                break;
            }
            consumed += count as u64;
            hasher.update(&buffer[..count]);
        }
        (consumed == size).then(|| hex::encode(hasher.finalize()))
    })
    .await
    .ok()
    .flatten()
}

pub(crate) async fn begin(
    turn: &TurnContext,
    cwd: &Path,
    argv: &[String],
    env: &HashMap<String, String>,
) -> Option<Admission> {
    if !eligible(turn) || !safe_argv(argv) {
        return None;
    }
    let env = probe_env(env)?;
    let expected = probe_env(&crate::exec_env::create_env(
        &turn.config.permissions.shell_environment_policy,
        None,
    ))?;
    let environment_sha256 = env_digest(&env);
    if environment_sha256 != env_digest(&expected) {
        return None;
    }
    let program = installed_analyzer(&env)?;
    let root = cwd.canonicalize().ok()?;
    let turn_root = turn
        .environments
        .single_local_environment_cwd()?
        .as_path()
        .canonicalize()
        .ok()?;
    if root != turn_root
        || !root.join("Cargo.toml").is_file()
        || program.starts_with(&root)
        || Path::new(&argv[0]).canonicalize().ok()? != program
    {
        return None;
    }
    let program_sha256 = digest_program(&program).await?;
    Some(Admission {
        argv: argv.to_vec(),
        root,
        program,
        program_sha256,
        environment_sha256,
    })
}

#[derive(Deserialize)]
struct Report<'a> {
    schema_version: u32,
    record_kind: &'a str,
    run_context: Context,
    run_receipt: Run,
    summary: Summary,
    #[serde(default)]
    architecture_closure_states: Vec<ArchitectureClosureState>,
}

#[derive(Deserialize)]
struct Context {
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Run {
    analysis_complete: bool,
    input_digests: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Summary {
    gate_status: Verdict,
}

#[derive(Deserialize)]
struct Announcement {
    record_kind: String,
    status_path: PathBuf,
    planned_report_path: PathBuf,
}

fn report_bytes(stdout: &[u8]) -> Option<&[u8]> {
    if stdout.len() > MAX_REPORT {
        return None;
    }
    // The scan supervisor adds a single line ending on stdout; KDA's
    // serialized on-disk report itself has no transport delimiter.
    let body = stdout
        .strip_suffix(b"\r\n")
        .or_else(|| stdout.strip_suffix(b"\n"))?;
    (!body.ends_with(b"\n")).then_some(body)
}

fn announcement(stderr: &[u8]) -> Option<Announcement> {
    let mut matching = stderr.split(|b| *b == b'\n').filter_map(|line| {
        let event: Announcement = serde_json::from_slice(line).ok()?;
        (event.record_kind == "analysis_checkpoint").then_some(event)
    });
    let event = matching.next()?;
    if matching.next().is_some()
        || !event.status_path.is_absolute()
        || !event.planned_report_path.is_absolute()
    {
        return None;
    }
    Some(event)
}

pub(crate) async fn retain(
    session: &Session,
    turn: &TurnContext,
    call_id: &str,
    admission: Admission,
    output: &ProcessOutputSnapshot,
    exit_code: i32,
    output_artifact: Option<artifacts::RawOutputArtifact>,
) -> Option<ExecCompilationProof> {
    if !matches!(exit_code, 0 | 1)
        || !output.output_closed
        || !output.aggregated_output_is_exact
        || !output.streams_are_exact
    {
        return None;
    }
    let event = announcement(&output.stderr)?;
    let stdout = report_bytes(&output.stdout)?;
    let report: Report<'_> = serde_json::from_slice(stdout).ok()?;
    if report.schema_version != 1
        || report.record_kind != "analysis_report"
        || !report.run_receipt.analysis_complete
        || !report
            .run_receipt
            .input_digests
            .contains_key("scan_reuse_inputs")
        || report.run_context.workspace_root.canonicalize().ok()? != admission.root
        || report.summary.gate_status.exit() != exit_code
    {
        return None;
    }
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(stdout)));
    if digest_program(&admission.program).await? != admission.program_sha256 {
        return None;
    }
    let proof = Receipt {
        kind: KIND.to_owned(),
        argv: admission.argv,
        call_id: call_id.to_owned(),
        root: admission.root,
        program: admission.program,
        program_sha256: admission.program_sha256,
        environment_sha256: admission.environment_sha256,
        status_path: event.status_path,
        report_sha256: digest,
        gate_status: report.summary.gate_status,
        architecture_closure_states: report.architecture_closure_states,
    };
    let thread = session.thread_id().to_string();
    let mut raw_output_artifact = output_artifact;
    if !raw_output_artifact
        .as_ref()
        .is_some_and(|artifact| artifact.capture_finalized_complete())
    {
        raw_output_artifact = Some(
            artifacts::create_raw_output_artifact(
                turn.config.codex_home.as_path(),
                &thread,
                &output.aggregated_output,
            )
            .await,
        );
    }
    let raw_output_artifact =
        raw_output_artifact.filter(|artifact| artifact.capture_finalized_complete())?;
    let canonical = codex_tools::CanonicalToolResult::json(serde_json::to_value(&proof).ok()?);
    let artifact = artifacts::create_durable_receipt_artifact(
        turn.config.codex_home.as_path(),
        &thread,
        &canonical,
    )
    .await;
    if !artifact.complete {
        return None;
    }
    let receipt_id = artifact.artifact_id()?;
    Some(ExecCompilationProof {
        receipt_id,
        criterion_evidence: None,
        raw_output_artifact,
        exit_code,
    })
}

#[derive(Deserialize)]
struct AssessmentResponse {
    schema_version: u32,
    operation: String,
    ok: bool,
    assessment: Assessment,
}

#[derive(Deserialize)]
struct Assessment {
    status: String,
    report_sha256: String,
    gate_status: Option<Verdict>,
}

async fn drain(mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::new();
    while let Some(chunk) = rx.recv().await {
        if chunk.len() > MAX_ASSESS_OUTPUT - bytes.len() {
            return Err(());
        }
        bytes.extend(chunk);
    }
    Ok(bytes)
}

pub(crate) async fn verify_current(
    turn: &TurnContext,
    proof: &Receipt,
    argv: &[String],
) -> Result<(), &'static str> {
    let started = Instant::now();
    let result = tokio::time::timeout(ASSESS_BUDGET, assess(turn, proof, argv))
        .await
        .unwrap_or(Err(
            "KDA receipt assessment timed out; no scan was launched",
        ));
    tracing::info!(
        event.name = "codex.kda.scan_receipt_assessment",
        turn_id = %turn.sub_id,
        scan_call_id = %proof.call_id,
        wall_us = started.elapsed().as_micros() as u64,
        report_sha256 = %proof.report_sha256,
        gate_status = ?proof.gate_status,
        architecture_state_groups = proof.architecture_closure_states.len(),
        outcome = ?result,
        "KDA assessed retained native validation evidence"
    );
    result
}

async fn assess(turn: &TurnContext, proof: &Receipt, argv: &[String]) -> Result<(), &'static str> {
    const UNAVAILABLE: &str = "KDA receipt cannot be assessed in this execution environment";
    const STALE: &str = "KDA scan evidence is stale, unavailable, or insufficient; only outstanding analysis remains";
    if proof.kind != KIND || proof.argv != argv || !safe_argv(argv) || !eligible(turn) {
        return Err(UNAVAILABLE);
    }
    let cwd = turn
        .environments
        .single_local_environment_cwd()
        .ok_or(UNAVAILABLE)?;
    if cwd.as_path().canonicalize().ok().as_ref() != Some(&proof.root) {
        return Err(UNAVAILABLE);
    }
    let env = probe_env(&crate::exec_env::create_env(
        &turn.config.permissions.shell_environment_policy,
        None,
    ))
    .ok_or(UNAVAILABLE)?;
    if env_digest(&env) != proof.environment_sha256
        || installed_analyzer(&env).as_ref() != Some(&proof.program)
        || digest_program(&proof.program).await.as_ref() != Some(&proof.program_sha256)
    {
        return Err(STALE);
    }
    let request = serde_json::json!({
        "op": "scan_assess", "status_path": proof.status_path, "report_sha256": proof.report_sha256,
    });
    let args = vec![
        "op".to_owned(),
        "--root".to_owned(),
        proof.root.to_str().ok_or(UNAVAILABLE)?.to_owned(),
        "--jobs".to_owned(),
        "2".to_owned(),
        "--deadline-ms".to_owned(),
        "17000".to_owned(),
        "--json".to_owned(),
        request.to_string(),
    ];
    let process = codex_utils_pty::pipe::spawn_process_no_stdin(
        proof.program.to_str().ok_or(UNAVAILABLE)?,
        &args,
        &proof.root,
        &env,
        &None,
    )
    .await
    .map_err(|_| UNAVAILABLE)?;
    let capture = process.session.output_capture();
    let (stdout, _, exit) =
        tokio::try_join!(drain(process.stdout_rx), drain(process.stderr_rx), async {
            process.exit_rx.await.map_err(|_| ())
        },)
        .map_err(|_| UNAVAILABLE)?;
    if !capture.complete() {
        return Err(UNAVAILABLE);
    }
    let response: AssessmentResponse = serde_json::from_slice(&stdout).map_err(|_| UNAVAILABLE)?;
    if response.schema_version != 1
        || response.operation != "scan_assess"
        || response.assessment.report_sha256 != proof.report_sha256
    {
        return Err(STALE);
    }
    // Missing independent coverage cannot admit a pass or erase a denial
    // confirmed for the same report and current inputs.
    match (
        response.assessment.status.as_str(),
        proof.gate_status,
        response.assessment.gate_status,
        response.ok,
        exit,
    ) {
        ("current", Verdict::Pass, Some(Verdict::Pass), true, 0) => Ok(()),
        ("current" | "insufficient_coverage", Verdict::Deny, Some(Verdict::Deny), false, 4) => {
            Err(current_denial(proof))
        }
        _ => Err(STALE),
    }
}

// KDA owns the aggregate verdict. These source-bound groups select the next
// action; neither a completed check nor a proof gap can clear a denial.
fn current_denial(proof: &Receipt) -> &'static str {
    let states = &proof.architecture_closure_states;
    let violation = states.iter().any(|state| {
        state.count != 0
            && state.execution == "completed"
            && state.evidence == "violated"
            && state.enforcement == "violation"
    });
    let proof_gap = |predicate: fn(&ArchitectureClosureState) -> bool| {
        states.iter().any(|state| {
            state.count != 0
                && state.evidence == "unknown"
                && state.enforcement == "proof_required"
                && predicate(state)
        })
    };
    if violation && proof_gap(|_| true) {
        "current KDA denial: correct the proven violations and address the separate proof gaps in the retained report; do not rerun unchanged analysis"
    } else if violation {
        "current KDA denial: correct the proven violations in the retained report; do not rerun unchanged analysis"
    } else if proof_gap(|state| state.cause == "architecture-closure-missing-instrumentation") {
        "current KDA denial: add the missing observations and finish outstanding checks in the retained report; do not rerun unchanged analysis"
    } else if proof_gap(|state| state.execution == "incomplete" || state.execution == "unverified")
    {
        "current KDA denial: complete the outstanding checks in the retained report; do not rerun completed analysis on unchanged inputs"
    } else if proof_gap(|state| state.execution == "completed") {
        "current KDA denial: completed analysis did not prove required closure; seek independent evidence instead of repeating analysis or rewriting solely for the analyzer"
    } else {
        "current KDA denial; address the findings without rerunning unchanged analysis"
    }
}

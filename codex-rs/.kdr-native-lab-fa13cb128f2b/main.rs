// KDR lab driver (opt-in, not a test): public-API workloads over KD4 crates so one native binary per
// KD4 tree can verify storage, rollout, thread-store, state and image behavior in an isolated home.
// Subcommands take `--key value` pairs and print one JSON line on stdout (hold-lock prints a
// "locked" line first). Every API failure is reported as {"ok":false,"kind":..,"error":..}.
// It never touches a live Codex home: callers pass a fresh --home. Diagnostic pause/fault hooks
// live in the (never delivered) lab-only KD4 trees and are driven through KD4_LO_DIAG_DIR by the
// runner, not by this file.
use codex_agent_task_store::*;
use codex_state::{LogQuery, SortDirection, SortKey, StateRuntime, ThreadFilterOptions,
    ThreadMetadataBuilder};
use codex_thread_store::{LocalThreadStore, LocalThreadStoreConfig};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Args {
    raw: HashMap<String, String>,
    numeric: HashMap<String, u64>,
}

const WORKER_THREADS: usize = 2;
type Res = Result<Value, Value>;

fn fail(kind: impl Into<String>, error: impl ToString) -> Value {
    json!({"ok": false, "kind": kind.into(), "error": error.to_string()})
}

fn io_fail(error: &std::io::Error) -> Value {
    let mut value = fail(format!("{:?}", error.kind()), error);
    value["raw_os_error"] = json!(error.raw_os_error());
    value
}

fn store_fail(error: &StoreError) -> Value {
    match error {
        StoreError::Io(io) => io_fail(io),
        other => {
            let debug = format!("{other:?}");
            let kind: String = debug
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            fail(format!("StoreError::{kind}"), other)
        }
    }
}

fn image_fail(error: &image::ImageError) -> Value {
    match error {
        image::ImageError::IoError(io) => io_fail(io),
        other => fail("ImageError", other),
    }
}

fn req(args: &Args, key: &str) -> Result<String, Value> {
    opt(args, key).ok_or_else(|| fail("usage", format!("missing --{key}")))
}

fn opt(args: &Args, key: &str) -> Option<String> {
    args.raw.get(key).cloned()
}

fn num(args: &Args, key: &str, default: u64) -> u64 {
    args.numeric.get(key).copied().unwrap_or(default)
}

fn parse_args(argv: &[String]) -> Result<Args, Value> {
    let mut args = Args { raw: HashMap::new(), numeric: HashMap::new() };
    let mut iter = argv.iter();
    while let Some(key) = iter.next() {
        let name = key.strip_prefix("--").filter(|name| !name.is_empty())
            .ok_or_else(|| fail("usage", format!("expected --key, got {key:?}")))?;
        let value = iter.next().filter(|value| !value.starts_with("--"))
            .ok_or_else(|| fail("usage", format!("missing value for --{name}")))?;
        if args.raw.insert(name.to_string(), value.clone()).is_some() {
            return Err(fail("usage", format!("duplicate --{name}")));
        }

        let limit = match name {
            "count" | "threads" => usize::MAX as u64,
            "blocking-threads" => (usize::MAX - WORKER_THREADS) as u64,
            "history" | "certify" => 1,
            "ms" | "occupy-ms" | "wait-ms" | "settle-ms" | "arm-delay-ms" |
            "rows" | "limit-s" | "secs" | "max-plain-bytes" => u64::MAX,
            "limits" | "sizes" => {
                for token in value.split(',') {
                    limit_token(token)?;
                }
                continue;
            }
            _ => continue,
        };
        let invalid = || fail("usage", format!("invalid --{name} value {value:?}"));
        let number: u64 = value.parse().map_err(|_| invalid())?;
        if number > limit {
            return Err(invalid());
        }
        let duration = match name {
            "ms" | "occupy-ms" | "wait-ms" | "settle-ms" | "arm-delay-ms" =>
                Some(Duration::from_millis(number)),
            "limit-s" | "secs" => Some(Duration::from_secs(number)),
            _ => None,
        };
        if duration.is_some_and(|duration| Instant::now().checked_add(duration).is_none()) {
            return Err(invalid());
        }
        args.numeric.insert(name.to_string(), number);
    }
    Ok(args)
}

fn emit(value: &Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn sha_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn capsule_dir(home: &Path) -> PathBuf {
    // The coordination root is `<state codex_home>/agent-task-coordination` (private constant).
    home.join("state").join("agent-task-coordination").join("task_capsules")
}

async fn open_store(home: &Path) -> Result<(Arc<StateRuntime>, LocalAgentTaskStore), Value> {
    let state = StateRuntime::init(home.join("state"), "kdr-lab".into())
        .await
        .map_err(|error| fail("StateInit", format!("{error:#}")))?;
    match LocalAgentTaskStore::initialize(&state).await {
        Ok(store) => Ok((state, store)),
        Err(error) => {
            let value = store_fail(&error);
            state.close().await;
            Err(value)
        }
    }
}

fn draft(index: usize) -> AssignmentDraft {
    AssignmentDraft {
        root_session_id: "kdr-lo-lab".into(),
        independent_verification: false,
        admission_origin: AssignmentAdmissionOrigin::Typed,
        role: AgentRole::Explorer,
        capability_profile: AgentRole::Explorer.capability_profile(),
        objective: format!("Lab capsule lifecycle probe {index}"),
        acceptance_criteria: vec![AcceptanceCriterion {
            id: "result".into(),
            text: "Return the bounded lab result".into(),
            evidence_policy: Some(CriterionEvidencePolicy {
                kind: CriterionEvidenceRequirement::ReportOnly,
                required_evidence: None,
                freshness: EvidenceFreshness::Current,
            }),
        }],
        read_scope: vec![RepoScope { path: ".".into(), recursive: true }],
        write_scope: Vec::new(),
        stop_condition: "Seal one lab receipt".into(),
        dependencies: Vec::new(),
        risk_hints: Vec::new(),
        required_evidence: Vec::new(),
        prohibited_changes: Vec::new(),
        contract_claims: Vec::new(),
        relation: None,
        architecture_contract_ref: None,
    }
}

// ---- capsule lifecycle -------------------------------------------------------------------

/// Fresh home + repo + store; admit `--count` assignments and write each canonical payload.
async fn capsule_new(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    let count = num(args, "count", 1) as usize;
    std::fs::create_dir(&home).map_err(|e| io_fail(&e))?;
    let repo = home.join("work");
    std::fs::create_dir(&repo).map_err(|e| io_fail(&e))?;
    std::fs::write(repo.join("input.rs"), b"fn main() {}\n").map_err(|e| io_fail(&e))?;
    let lab = home.join("lab");
    std::fs::create_dir(&lab).map_err(|e| io_fail(&e))?;
    let (state, store) = open_store(&home).await?;
    let mut items = Vec::new();
    let mut failure = None;
    for index in 0..count {
        let admitted = store
            .create_admitted_assignment_for_agent(
                &repo,
                draft(index),
                format!("/root/lab{index}"),
                format!("lab{index}"),
                "kdr-lo-lab".into(),
            )
            .await;
        let admitted = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                failure = Some(store_fail(&error));
                break;
            }
        };
        let assignment = &admitted.assignment;
        let attempt = &admitted.attempt;
        let capsule = TaskCapsuleV1 {
            schema_version: 1,
            assignment_id: assignment.assignment_id,
            attempt_id: attempt.attempt_id,
            role: assignment.role,
            capability_profile: assignment.capability_profile.clone(),
            requirements: assignment.acceptance_criteria.clone(),
            objective: assignment.objective.clone(),
            read_scope: assignment.read_scope.clone(),
            write_scope: assignment.write_scope.clone(),
            stop_condition: assignment.stop_condition.clone(),
            dependencies: assignment.dependencies.clone(),
            risk_hints: assignment.risk_hints.clone(),
            contract_claims: assignment.contract_claims.clone(),
            relation: assignment.relation.clone(),
            architecture_contract_ref: assignment.architecture_contract_ref.clone(),
            integration_plan: assignment.integration_plan.clone(),
            relevant_handles: Vec::new(),
            workspace_epoch: assignment.start_epoch,
            workspace_manifest_hash: String::new(),
            source_manifest: None,
            source_manifest_error: None,
            prohibited_changes: assignment.prohibited_changes.clone(),
            required_evidence: assignment.required_evidence.clone(),
        };
        let payload = match serde_json::to_string(&capsule) {
            Ok(payload) => payload,
            Err(error) => {
                failure = Some(fail("Serialize", error));
                break;
            }
        };
        let file = lab.join(format!("payload-{index}.json"));
        std::fs::write(&file, &payload).map_err(|e| io_fail(&e))?;
        items.push(json!({
            "index": index,
            "assignment_id": assignment.assignment_id.to_string(),
            "attempt_id": attempt.attempt_id.to_string(),
            "payload_file": file.to_string_lossy(),
            "payload_sha256": sha_hex(payload.as_bytes()),
            "payload_bytes": payload.len(),
        }));
    }
    store.close().await;
    state.close().await;
    if let Some(failure) = failure {
        return Err(failure);
    }
    Ok(json!({"ok": true, "home": home.to_string_lossy(), "capsule_dir": capsule_dir(&home).to_string_lossy(),
        "database": home.join("state").join("agent-task-coordination").join("agent_tasks.sqlite").to_string_lossy(),
        "items": items}))
}

fn inventory(dir: &Path) -> (Vec<Value>, Vec<Value>) {
    let mut names = Vec::new();
    let mut errors = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            errors.push(json!({"operation": "read_dir", "path": dir.to_string_lossy(), "error": io_fail(&error)}));
            return (names, errors);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                errors.push(json!({"operation": "read_entry", "path": dir.to_string_lossy(), "error": io_fail(&error)}));
                continue;
            }
        };
        let len = match entry.metadata() {
            Ok(metadata) => Some(metadata.len()),
            Err(error) => {
                errors.push(json!({"operation": "metadata", "path": entry.path().to_string_lossy(), "error": io_fail(&error)}));
                None
            }
        };
        names.push(json!({"name": entry.file_name().to_string_lossy(), "bytes": len}));
    }
    names.sort_by_key(|item| item["name"].as_str().unwrap_or("").to_string());
    (names, errors)
}

fn report_inventory(out: &mut Value, dir: &Path) {
    let (names, errors) = inventory(dir);
    out["dir_complete"] = json!(errors.is_empty());
    out["dir_errors"] = json!(errors);
    out["dir"] = json!(names);
}

/// Optional barrier: sync waits only (tokio::fs may be starved by a deliberately occupied pool).
fn wait_for_file(path: &str, limit: Duration) -> bool {
    let start = Instant::now();
    while !Path::new(path).exists() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

async fn capsule_attach(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    let assignment = AssignmentId::parse(&req(args, "assignment")?).map_err(|e| store_fail(&e))?;
    let attempt = AttemptId::parse(&req(args, "attempt")?).map_err(|e| store_fail(&e))?;
    let payload = std::fs::read_to_string(req(args, "payload")?).map_err(|e| io_fail(&e))?;
    let (state, store) = open_store(&home).await?;
    let occupy_ms = num(args, "occupy-ms", 0);
    if occupy_ms > 0 {
        // Hold the runtime's (single) blocking thread: models a saturated blocking pool.
        let _ = tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_millis(occupy_ms))
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if let Some(ready) = opt(args, "ready") {
        std::fs::write(ready, b"ready").map_err(|e| io_fail(&e))?;
    }
    if let Some(go) = opt(args, "go") {
        if !wait_for_file(&go, Duration::from_secs(180)) {
            return Err(fail("LabBarrier", "go file never appeared"));
        }
    }
    let started = Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(num(args, "limit-s", 90)),
        store.attach_task_capsule(assignment, attempt, payload.clone()),
    )
    .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let dir = capsule_dir(&home);
    let published = dir.join(format!("{assignment}.json"));
    let published_sha = std::fs::read(&published).ok().map(|bytes| sha_hex(&bytes));
    let mut out = match &result {
        Ok(Ok(_)) => json!({"ok": true}),
        Ok(Err(error)) => store_fail(error),
        Err(_) => fail("LabHang", "attach did not return within the lab limit"),
    };
    out["elapsed_ms"] = json!(elapsed_ms);
    out["capsule_file_exists"] = json!(published.exists());
    out["capsule_file_sha256"] = json!(published_sha);
    out["payload_sha256"] = json!(sha_hex(payload.as_bytes()));
    // The state read can only run when the blocking pool is free again.
    let task = tokio::time::timeout(Duration::from_secs(20), store.get_agent_task(assignment, Some(0))).await;
    out["assignment_has_capsule"] = match task {
        Ok(Ok(task)) => json!(task.assignment.task_capsule.is_some()),
        Ok(Err(error)) => json!(format!("read failed: {error}")),
        Err(_) => json!("read timed out"),
    };
    report_inventory(&mut out, &dir);
    store.close().await;
    state.close().await;
    Ok(out)
}

/// Open the store (runs startup reconcile) and report the capsule directory afterwards.
async fn capsule_init(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    let started = Instant::now();
    let (state, store) = open_store(&home).await?;
    let init_ms = started.elapsed().as_millis() as u64;
    let mut out = json!({"ok": true, "init_ms": init_ms});
    report_inventory(&mut out, &capsule_dir(&home));
    if let Some(id) = opt(args, "assignment") {
        let id = AssignmentId::parse(&id).map_err(|e| store_fail(&e))?;
        out["assignment_has_capsule"] = match store.get_agent_task(id, Some(0)).await {
            Ok(task) => json!(task.assignment.task_capsule.is_some()),
            Err(error) => json!(format!("read failed: {error}")),
        };
    }
    store.close().await;
    state.close().await;
    Ok(out)
}

/// Hold an exclusive OS lock on `--file` (create, no truncate) like a live capsule owner.
fn hold_lock(args: &Args) -> Res {
    let path = req(args, "file")?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| io_fail(&e))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(fail("WouldBlock", "already locked")),
        Err(std::fs::TryLockError::Error(error)) => return Err(io_fail(&error)),
    }
    emit(&json!({"ok": true, "locked": true}));
    std::thread::sleep(Duration::from_millis(num(args, "ms", 60_000)));
    drop(file);
    Ok(json!({"ok": true, "released": true}))
}

// ---- rollout -----------------------------------------------------------------------------

async fn rollout_move(args: &Args) -> Res {
    let src = PathBuf::from(req(args, "src")?);
    let dst = PathBuf::from(req(args, "dst-dir")?);
    let started = Instant::now();
    let result = codex_rollout::move_rollout_to_directory(&src, &dst).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut out = match result {
        Ok(path) => json!({"ok": true, "path": path.to_string_lossy()}),
        Err(error) => io_fail(&error),
    };
    out["elapsed_ms"] = json!(elapsed_ms);
    Ok(out)
}

async fn compress_run(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    let wait_ms = num(args, "wait-ms", 5_000);
    let settle_ms = num(args, "settle-ms", 2_000);
    let expect = opt(args, "expect").map(PathBuf::from);
    let worker = codex_rollout::spawn_rollout_compression_worker(home.clone());
    if worker.is_none() {
        return Err(fail("NoRuntime", "compression worker was not spawned"));
    }
    let started = Instant::now();
    let mut seen_ms = None;
    loop {
        if let Some(path) = &expect {
            if path.exists() {
                seen_ms = Some(started.elapsed().as_millis() as u64);
                break;
            }
        }
        if started.elapsed() >= Duration::from_millis(wait_ms) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Let the run reach its end state (completed-run marker persisted or failed-run marker dropped).
    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
    let marker = home.join(".tmp").join("rollout-compression.lock");
    let marker_len = std::fs::metadata(&marker).map(|m| m.len()).ok();
    let marker_text = std::fs::read_to_string(&marker).map_err(|e| e.to_string());
    drop(worker);
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(json!({"ok": true, "expected_seen_ms": seen_ms, "marker_len": marker_len,
        "marker_text": marker_text.as_ref().ok(), "marker_read_error": marker_text.as_ref().err()}))
}

fn zst_write(args: &Args) -> Res {
    let src = req(args, "src")?;
    let dst = req(args, "dst")?;
    let bytes = std::fs::read(&src).map_err(|e| io_fail(&e))?;
    let packed = zstd::encode_all(&bytes[..], 3).map_err(|e| io_fail(&e))?;
    std::fs::write(&dst, &packed).map_err(|e| io_fail(&e))?;
    Ok(json!({"ok": true, "plain_bytes": bytes.len(), "zst_bytes": packed.len()}))
}

fn zst_inspect(args: &Args) -> Res {
    use std::io::Read;
    let path = req(args, "path")?;
    let file = std::fs::File::open(path).map_err(|e| io_fail(&e))?;
    let mut decoder = zstd::stream::read::Decoder::new(file).map_err(|e| io_fail(&e))?;
    let limit = num(args, "max-plain-bytes", 0);
    let mut buffer = [0u8; 8192];
    let mut digest = Sha256::new();
    let mut bytes = 0u64;
    loop {
        let got = decoder.read(&mut buffer).map_err(|e| io_fail(&e))?;
        if got == 0 {
            break;
        }
        bytes = bytes.checked_add(got as u64).filter(|bytes| *bytes <= limit)
            .ok_or_else(|| fail("LabDecode", "decompressed data exceeds --max-plain-bytes"))?;
        digest.update(&buffer[..got]);
    }
    Ok(json!({"ok": true, "plain_bytes": bytes, "plain_sha256": hex::encode(digest.finalize())}))
}

// ---- thread-store ------------------------------------------------------------------------

async fn thread_read(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    let rollout = PathBuf::from(req(args, "rollout")?);
    let history = num(args, "history", 1) == 1;
    let store = LocalThreadStore::new(
        LocalThreadStoreConfig {
            codex_home: home.clone(),
            sqlite_home: home.join("state"),
            default_model_provider_id: "kdr-lab".into(),
        },
        None,
    );
    match store.read_thread_by_rollout_path(rollout, true, history).await {
        Ok(thread) => Ok(json!({"ok": true, "thread_id": thread.thread_id.to_string(),
            "history_items": thread.history.as_ref().map(|h| h.items.len())})),
        Err(error) => Err(fail("ThreadStoreError", error)),
    }
}

// ---- state -------------------------------------------------------------------------------

fn limit_token(token: &str) -> Result<Option<usize>, Value> {
    Ok(match token {
        "none" => None,
        "usize_max" => Some(usize::MAX),
        "pow63" => Some(1usize.checked_shl(63)
            .ok_or_else(|| fail("usage", "pow63 does not fit usize"))?),
        "i64_max" => Some(usize::try_from(i64::MAX)
            .map_err(|_| fail("usage", "i64_max does not fit usize"))?),
        other => Some(other.parse().map_err(|_| fail("usage", format!("bad limit {other}")))?),
    })
}

async fn state_logs(args: &Args) -> Res {
    use tracing_subscriber::prelude::*;
    let home = PathBuf::from(req(args, "home")?);
    let limits = req(args, "limits")?;
    std::fs::create_dir(&home).map_err(|e| io_fail(&e))?;
    let state = StateRuntime::init(home.join("state"), "kdr-lab".into())
        .await
        .map_err(|error| fail("StateInit", format!("{error:#}")))?;
    let layer = codex_state::log_db::start(state.clone());
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    tracing::subscriber::with_default(subscriber, || {
        for index in 0..num(args, "rows", 5) {
            tracing::info!(target: "kdr_lo_lab", "lab log row {index}");
        }
    });
    layer.flush().await.map_err(|e| fail("Flush", format!("{e:#}")))?;
    let mut calls = Vec::new();
    for token in limits.split(',') {
        let limit = limit_token(token)?;
        let query = LogQuery { include_threadless: true, limit, ..Default::default() };
        calls.push(match state.query_logs(&query).await {
            Ok(rows) => json!({"limit": token, "ok": true, "rows": rows.len()}),
            Err(error) => json!({"limit": token, "ok": false, "error": format!("{error:#}")}),
        });
    }
    state.close().await;
    Ok(json!({"ok": true, "calls": calls}))
}

async fn state_threads(args: &Args) -> Res {
    use codex_protocol::ThreadId;
    use codex_protocol::protocol::SessionSource;
    let home = PathBuf::from(req(args, "home")?);
    let sizes = req(args, "sizes")?;
    std::fs::create_dir(&home).map_err(|e| io_fail(&e))?;
    let state = StateRuntime::init(home.join("state"), "kdr-lab".into())
        .await
        .map_err(|error| fail("StateInit", format!("{error:#}")))?;
    let mut order: HashMap<String, usize> = HashMap::new();
    for index in 0..num(args, "threads", 5) as usize {
        let id = ThreadId::new();
        let created = chrono::Utc::now() - chrono::Duration::minutes((10 - index.min(9)) as i64);
        let mut meta = ThreadMetadataBuilder::new(
            id,
            home.join("sessions").join(format!("lab-{index}.jsonl")),
            created,
            SessionSource::Cli,
        )
        .build("kdr-lab");
        meta.first_user_message = Some(format!("lab thread {index}"));
        meta.preview = Some(format!("lab thread {index}"));
        order.insert(id.to_string(), index);
        state.upsert_thread(&meta).await.map_err(|e| fail("Upsert", format!("{e:#}")))?;
    }
    let mut calls = Vec::new();
    for token in sizes.split(',') {
        let size = limit_token(token)?.unwrap_or(usize::MAX);
        let page = state
            .list_threads(
                size,
                ThreadFilterOptions {
                    project_id: None,
                    archived_only: false,
                    allowed_sources: &[],
                    model_providers: None,
                    cwd_filters: None,
                    anchor: None,
                    sort_key: SortKey::CreatedAt,
                    sort_direction: SortDirection::Desc,
                    search_term: None,
                },
            )
            .await;
        calls.push(match page {
            Ok(page) => json!({"call": "list_threads", "size": token, "ok": true,
                "items": page.items.len(), "next_anchor": page.next_anchor.is_some(),
                "order": page.items.iter().map(|m| order.get(&m.id.to_string()).copied()).collect::<Vec<_>>()}),
            Err(error) => json!({"call": "list_threads", "size": token, "ok": false, "error": format!("{error:#}")}),
        });
        let ids = state.list_thread_ids(size, None, SortKey::CreatedAt, &[], None, false).await;
        calls.push(match ids {
            Ok(ids) => json!({"call": "list_thread_ids", "size": token, "ok": true, "items": ids.len(),
                "order": ids.iter().map(|id| order.get(&id.to_string()).copied()).collect::<Vec<_>>()}),
            Err(error) => json!({"call": "list_thread_ids", "size": token, "ok": false, "error": format!("{error:#}")}),
        });
    }
    state.close().await;
    Ok(json!({"ok": true, "calls": calls}))
}

async fn index_await(args: &Args) -> Res {
    let home = PathBuf::from(req(args, "home")?);
    std::fs::create_dir(&home).map_err(|e| io_fail(&e))?;
    let state = StateRuntime::init(home.join("state"), "kdr-lab".into())
        .await
        .map_err(|error| fail("StateInit", format!("{error:#}")))?;
    if num(args, "certify", 1) == 1 {
        let claim = state
            .claim_backfill(60)
            .await
            .map_err(|e| fail("Claim", format!("{e:#}")))?
            .ok_or_else(|| fail("Claim", "no backfill claim was available"))?;
        state
            .complete_backfill_claim(&claim, None)
            .await
            .map_err(|e| fail("Complete", format!("{e:#}")))?;
    }
    let certified_before = state.thread_index_certified().await;
    let delay = num(args, "arm-delay-ms", 0);
    if delay > 0 {
        // The one-shot delay hook (lab-only trees) is armed only after init and certification.
        let dir = std::env::var_os("KD4_LO_DIAG_DIR")
            .ok_or_else(|| fail("usage", "--arm-delay-ms needs KD4_LO_DIAG_DIR"))?;
        std::fs::write(PathBuf::from(dir).join("backfill.delay_ms"), delay.to_string())
            .map_err(|e| io_fail(&e))?;
    }
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(num(args, "limit-s", 120)), state.await_thread_index()).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    state.close().await;
    Ok(match result {
        Ok(value) => json!({"ok": true, "certified_before": certified_before, "result": value, "elapsed_ms": elapsed_ms}),
        Err(_) => json!({"ok": false, "kind": "LabHang", "elapsed_ms": elapsed_ms}),
    })
}

// ---- images ------------------------------------------------------------------------------

fn image_dims(args: &Args) -> Res {
    let path = PathBuf::from(req(args, "path")?);
    let started = Instant::now();
    let result = codex_utils_image::prompt_image_dimensions_from_path(&path);
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut out = match result {
        Ok((width, height)) => json!({"ok": true, "width": width, "height": height}),
        Err(error) => image_fail(&error),
    };
    out["elapsed_ms"] = json!(elapsed_ms);
    Ok(out)
}

fn image_read_source(args: &Args) -> Res {
    let path = PathBuf::from(req(args, "path")?);
    Ok(match codex_utils_image::read_image_source(&path) {
        Ok(bytes) => json!({"ok": true, "bytes": bytes.len(), "sha256": sha_hex(&bytes)}),
        Err(error) => io_fail(&error),
    })
}

fn gif_bytes(width: u32, height: u32) -> Result<Vec<u8>, Value> {
    let rgb = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(rgb)
        .write_to(&mut cursor, image::ImageFormat::Gif)
        .map_err(|e| image_fail(&e))?;
    Ok(cursor.into_inner())
}

fn make_images(args: &Args) -> Res {
    let dir = PathBuf::from(req(args, "dir")?);
    std::fs::create_dir_all(&dir).map_err(|e| io_fail(&e))?;
    let mut files = Vec::new();
    for (name, format, width, height) in [
        ("small.png", image::ImageFormat::Png, 9u32, 4u32),
        ("small.jpg", image::ImageFormat::Jpeg, 11, 6),
        ("small.webp", image::ImageFormat::WebP, 13, 8),
    ] {
        let rgb = image::RgbImage::from_pixel(width, height, image::Rgb([20, 120, 220]));
        image::DynamicImage::ImageRgb8(rgb)
            .save_with_format(dir.join(name), format)
            .map_err(|e| image_fail(&e))?;
        files.push(json!({"name": name, "width": width, "height": height}));
    }
    let small = gif_bytes(7, 5)?;
    let wide = gif_bytes(321, 123)?;
    std::fs::write(dir.join("small.gif"), &small).map_err(|e| io_fail(&e))?;
    std::fs::write(dir.join("wide.gif"), &wide).map_err(|e| io_fail(&e))?;
    files.push(json!({"name": "small.gif", "width": 7, "height": 5}));
    files.push(json!({"name": "wide.gif", "width": 321, "height": 123}));
    // A valid GIF header followed by zero padding past the 64 MiB source limit.
    let mut big = wide;
    big.resize(65 * 1024 * 1024, 0);
    std::fs::write(dir.join("big.gif"), &big).map_err(|e| io_fail(&e))?;
    files.push(json!({"name": "big.gif", "width": 321, "height": 123, "bytes": big.len()}));
    Ok(json!({"ok": true, "files": files}))
}

/// Unhooked rename-flip race on the real FINAL binary (supplementary): the path alternates
/// between a 7x5 GIF and the oversize 321x123 GIF while dimensions are probed.
fn image_race(args: &Args) -> Res {
    let dir = PathBuf::from(req(args, "dir")?);
    let secs = num(args, "secs", 20);
    let (small, big, path) = (dir.join("small.gif"), dir.join("big.gif"), dir.join("race.gif"));
    std::fs::rename(&small, &path).map_err(|e| io_fail(&e))?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flipper = {
        let stop = stop.clone();
        let (small, big, path) = (small.clone(), big.clone(), path.clone());
        std::thread::spawn(move || {
            let mut flips = 0u64;
            let mut flip_errors = 0u64;
            let mut holds_small = true;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let (home, incoming) = if holds_small { (&small, &big) } else { (&big, &small) };
                if std::fs::rename(&path, home).is_err() || std::fs::rename(incoming, &path).is_err() {
                    flip_errors += 1;
                    // Restore a consistent state if the second rename failed.
                    if !path.exists() {
                        let _ = std::fs::rename(home, &path);
                    }
                    continue;
                }
                holds_small = !holds_small;
                flips += 1;
            }
            (flips, flip_errors)
        })
    };
    let started = Instant::now();
    let (mut ok_small, mut ok_wide, mut rejected_size, mut transient_missing, mut other_err, mut total) =
        (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    while started.elapsed() < Duration::from_secs(secs) {
        total += 1;
        match codex_utils_image::prompt_image_dimensions_from_path(&path) {
            Ok((7, 5)) => ok_small += 1,
            Ok((321, 123)) => ok_wide += 1,
            Err(image::ImageError::IoError(error))
                if error.kind() == std::io::ErrorKind::InvalidInput
                    && error.to_string() == "image source must be a regular file no larger than 64 MiB" =>
            {
                rejected_size += 1
            }
            Err(image::ImageError::IoError(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                transient_missing += 1
            }
            _ => other_err += 1,
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (flips, flip_errors) = flipper.join().map_err(|_| fail("LabRace", "flipper panicked"))?;
    Ok(json!({"ok": true, "secs": secs, "probes": total, "flips": flips, "flip_errors": flip_errors,
        "ok_small": ok_small, "oversize_accepted_wide": ok_wide, "rejected_invalid_input": rejected_size,
        "transient_missing": transient_missing, "other_errors": other_err}))
}

// ---- dispatch ----------------------------------------------------------------------------

async fn dispatch(command: &str, args: &Args) -> Value {
    let result: Res = match command {
        "capsule-new" => capsule_new(args).await,
        "capsule-attach" => capsule_attach(args).await,
        "capsule-init" => capsule_init(args).await,
        "hold-lock" => hold_lock(args),
        "rollout-move" => rollout_move(args).await,
        "compress-run" => compress_run(args).await,
        "zst-write" => zst_write(args),
        "zst-inspect" => zst_inspect(args),
        "thread-read" => thread_read(args).await,
        "state-logs" => state_logs(args).await,
        "state-threads" => state_threads(args).await,
        "index-await" => index_await(args).await,
        "image-dims" => image_dims(args),
        "image-read-source" => image_read_source(args),
        "make-images" => make_images(args),
        "image-race" => image_race(args),
        other => Err(fail("usage", format!("unknown subcommand {other}"))),
    };
    match result {
        Ok(value) | Err(value) => value,
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = argv.first().cloned() else {
        eprintln!("usage: kd4-lo-lab <subcommand> [--key value ...]");
        std::process::exit(2);
    };
    let args = match parse_args(&argv[1..]) {
        Ok(args) => args,
        Err(error) => {
            emit(&error);
            std::process::exit(2);
        }
    };
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(WORKER_THREADS).enable_all();
    let blocking = num(&args, "blocking-threads", 0) as usize;
    if blocking > 0 {
        builder.max_blocking_threads(blocking);
    }
    let runtime = builder.build().expect("tokio runtime");
    let value = runtime.block_on(dispatch(&command, &args));
    emit(&value);
    // Do not wait for a deliberately occupied blocking thread.
    runtime.shutdown_timeout(Duration::from_secs(2));
    // A produced JSON result (including an API error under test) is a valid run; only usage errors fail.
    std::process::exit(if value["kind"].as_str() == Some("usage") { 2 } else { 0 });
}
